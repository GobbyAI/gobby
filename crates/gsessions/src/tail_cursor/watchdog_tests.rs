use super::{
    ProviderErrorKind, TranscriptFolders, WatchdogActivity, WatchdogSnapshot, read_watchdog,
};
use chrono::{DateTime, TimeDelta, Utc};
use serde_json::{Value, json};
use std::fs;
use std::path::Path;
use tempfile::TempDir;

const TIMESTAMP: &str = "2026-07-22T12:00:00Z";
type ErrorEvidence = (&'static str, usize, Option<DateTime<Utc>>, String);

#[derive(Debug)]
struct Judgment {
    completed: bool,
    terminal: bool,
    capacity: bool,
    error: Option<ErrorEvidence>,
}

fn judgment(source: &str, relative: &str, transcript: &str) -> Judgment {
    let snapshot = fixture_snapshot(source, relative, transcript);
    Judgment {
        completed: snapshot.conclusive_completion(),
        terminal: snapshot.conclusive_terminal(),
        capacity: snapshot.conclusive_capacity(),
        error: snapshot.current_provider_error().map(|error| {
            let kind = match error.kind {
                ProviderErrorKind::ApiError => "api_error",
                ProviderErrorKind::Capacity => "capacity",
                ProviderErrorKind::Retry => "retry",
                ProviderErrorKind::Terminal => "terminal",
            };
            (
                kind,
                error.event.line,
                error.event.timestamp,
                error.reason().into(),
            )
        }),
    }
}

fn fixture_snapshot(source: &str, relative: &str, transcript: &str) -> WatchdogSnapshot {
    let home = TempDir::new().unwrap();
    let path = home.path().join(relative);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, transcript).unwrap();
    let folders = TranscriptFolders::new(home.path(), None);
    read(&folders, source, &path).expect("local fixture")
}

fn read(folders: &TranscriptFolders, source: &str, path: &Path) -> Option<WatchdogSnapshot> {
    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(read_watchdog(folders, source, path))
}

fn jsonl(records: &[Value]) -> String {
    records.iter().map(|record| format!("{record}\n")).collect()
}

fn claude(records: &[Value]) -> Judgment {
    judgment(
        "claude",
        ".claude/projects/project/session.jsonl",
        &jsonl(records),
    )
}

fn claude_start() -> Value {
    json!({"type": "user", "timestamp": TIMESTAMP,
           "message": {"role": "user", "content": "continue"}})
}

fn claude_end() -> Value {
    json!({"type": "system", "subtype": "turn_duration", "timestamp": TIMESTAMP,
           "durationMs": 150, "messageCount": 2})
}

fn claude_output(text: &str) -> Value {
    json!({"type": "assistant", "timestamp": TIMESTAMP, "message": {
        "role": "assistant", "content": [{"type": "text", "text": text}]
    }})
}

#[test]
fn claude_structural_terminal_error_without_a_hook() {
    let mut output = claude_output(&format!("diagnostic\n\u{0007}{}", "x".repeat(300)));
    output["isApiErrorMessage"] = json!(true);
    output["apiErrorStatus"] = json!(502);
    let result = claude(&[claude_start(), output, claude_end()]);
    let (kind, line, timestamp, reason) = result.error.expect("terminal server error");
    assert_eq!(
        (kind, line, timestamp),
        ("terminal", 2, Some(TIMESTAMP.parse().unwrap()))
    );
    assert!(reason.starts_with("server_error (HTTP 502)"), "{reason}");
    assert!(!reason.chars().any(char::is_control));
    assert!(reason.chars().count() <= 240);
    assert!(result.terminal);
}

#[test]
fn claude_bare_oauth_label_is_terminal_without_a_hook() {
    let mut output = claude_output("diagnostic");
    output["isApiErrorMessage"] = json!(true);
    output["error"] = json!("oauth_org_not_allowed");
    let result = claude(&[claude_start(), output, claude_end()]);
    assert!(result.terminal);
    assert_eq!(
        result.error.map(|(_, _, _, reason)| reason),
        Some("oauth_org_not_allowed: diagnostic".into())
    );
}

#[test]
fn claude_numeric_auth_status_is_terminal_without_a_hook() {
    let mut output = claude_output("diagnostic");
    output["isApiErrorMessage"] = json!(true);
    output["apiErrorStatus"] = json!(403);
    let result = claude(&[claude_start(), output, claude_end()]);
    assert!(result.terminal);
    assert_eq!(
        result.error.map(|(_, _, _, reason)| reason),
        Some("authentication_failed (HTTP 403): diagnostic".into())
    );
}

#[test]
fn claude_invalid_duration_is_inconclusive() {
    let mut end = claude_end();
    end["durationMs"] = json!("invalid");
    assert!(!claude(&[claude_start(), end]).completed);
}

#[test]
fn claude_quoted_failure_is_ordinary_assistant_output() {
    let output = claude_output(r#"Example: {"isApiErrorMessage":true,"apiErrorStatus":403}"#);
    let result = claude(&[claude_start(), output, claude_end()]);
    assert!(result.completed);
    assert!(result.error.is_none());
    assert!(!result.terminal);
}

fn codex_event(kind: &str, fields: Value) -> Value {
    let mut payload = fields.as_object().unwrap().clone();
    payload.insert("type".into(), json!(kind));
    json!({"type": "event_msg", "timestamp": TIMESTAMP, "payload": payload})
}

fn codex(transcript: &str) -> Judgment {
    judgment("codex", ".codex/sessions/rollout-session.jsonl", transcript)
}

#[test]
fn codex_exact_capacity_between_start_and_completion() {
    let records = [
        codex_event("task_started", json!({})),
        codex_event(
            "error",
            json!({
                "message": "Selected model is at capacity. Please try a different model.",
                "codex_error_info": "server_overloaded"
            }),
        ),
        codex_event("task_complete", json!({})),
    ];
    let transcript = format!("{}\n{}", jsonl(&records[..1]), jsonl(&records[1..]));
    let result = codex(&transcript);
    assert_eq!(
        result.error,
        Some((
            "capacity",
            3,
            Some(TIMESTAMP.parse().unwrap()),
            "server_overloaded".into()
        ))
    );
    assert!(result.capacity);
    assert!(result.completed);
    assert!(!result.terminal);
}

#[test]
fn codex_abort_supersedes_completion() {
    let records = [
        codex_event("task_started", json!({})),
        codex_event("task_complete", json!({})),
        codex_event("turn_aborted", json!({"reason": "interrupted"})),
    ];
    assert!(!codex(&jsonl(&records)).completed);
}

#[test]
fn codex_malformed_latest_turn_is_inconclusive() {
    let start = jsonl(&[codex_event("task_started", json!({}))]);
    let end = jsonl(&[codex_event("task_complete", json!({}))]);
    assert!(!codex(&format!("{start}{{broken\n{end}")).completed);
}

#[test]
fn codex_task_complete_with_quota_error_is_terminal() {
    let records = [
        codex_event("task_started", json!({})),
        codex_event(
            "task_complete",
            json!({"error": {
                "message": "Account-specific reset details",
                "codex_error_info": "usage_limit_exceeded"
            }}),
        ),
    ];
    let result = codex(&jsonl(&records));
    assert_eq!(
        result.error,
        Some((
            "terminal",
            2,
            Some(TIMESTAMP.parse().unwrap()),
            "usage_limit_exceeded".into()
        ))
    );
    assert!(result.terminal);
}

#[test]
fn codex_quoted_failure_is_ordinary_assistant_output() {
    let records = [
        codex_event("task_started", json!({})),
        codex_event(
            "agent_message",
            json!({"message": r#"Example: {"codex_error_info":"server_overloaded"}"#}),
        ),
        codex_event("task_complete", json!({})),
    ];
    let result = codex(&jsonl(&records));
    assert!(result.completed);
    assert!(result.error.is_none());
    assert!(!result.capacity);
}

#[test]
fn droid_session_end_completes_without_an_error() {
    let records = [
        json!({"type": "session_start"}),
        json!({"type": "session_end", "timestamp": TIMESTAMP}),
    ];
    let result = judgment(
        "droid",
        ".factory/sessions/project/session.jsonl",
        &jsonl(&records),
    );
    assert!(result.completed);
    assert!(result.error.is_none());
}

fn grok_update(kind: &str, fields: Value) -> Value {
    let mut update = fields.as_object().unwrap().clone();
    update.insert("sessionUpdate".into(), json!(kind));
    json!({"jsonrpc": "2.0", "method": "_x.ai/session/update", "timestamp": 1784721600,
           "params": {"sessionId": "session-id", "update": update}})
}

fn grok(records: &[Value]) -> Judgment {
    judgment(
        "grok",
        ".grok/sessions/project/session/updates.jsonl",
        &jsonl(records),
    )
}

#[test]
fn grok_only_end_turn_completes() {
    for (stop_reason, completed) in [("end_turn", true), ("user_interrupt", false)] {
        let records = [
            grok_update(
                "user_message_chunk",
                json!({"content": {"text": "continue"}}),
            ),
            grok_update(
                "turn_completed",
                json!({"prompt_id": "prompt-id", "stop_reason": stop_reason}),
            ),
        ];
        assert_eq!(grok(&records).completed, completed, "{stop_reason}");
    }
}

#[test]
fn grok_retry_state_is_current_diagnostic_evidence() {
    let records = [
        grok_update(
            "user_message_chunk",
            json!({"content": {"text": "continue"}}),
        ),
        grok_update(
            "retry_state",
            json!({"type": "retrying", "attempt": 2, "max_retries": 15, "reason": "private detail"}),
        ),
        grok_update(
            "turn_completed",
            json!({"prompt_id": "prompt-id", "stop_reason": "end_turn"}),
        ),
    ];
    let result = grok(&records);
    assert_eq!(
        result.error,
        Some((
            "retry",
            2,
            Some(TIMESTAMP.parse().unwrap()),
            "retrying".into()
        ))
    );
    assert!(result.completed);
    assert!(!result.terminal);
    assert!(!result.capacity);
}

#[test]
fn grok_quoted_retry_state_is_ordinary_assistant_output() {
    let output = grok_update(
        "agent_message_chunk",
        json!({"content": {"type": "text", "text": r#"Example: {"sessionUpdate":"retry_state"}"#}}),
    );
    let result = grok(&[output]);
    assert!(!result.completed);
    assert!(result.error.is_none());
}

#[test]
fn agy_planner_text_completes() {
    let records = [
        json!({"source": "USER_EXPLICIT", "type": "USER_INPUT", "created_at": TIMESTAMP, "content": "continue"}),
        json!({"source": "MODEL", "type": "PLANNER_RESPONSE", "created_at": TIMESTAMP, "content": "done"}),
    ];
    let result = judgment(
        "agy",
        ".gemini/antigravity-cli/brain/session/.system_generated/logs/transcript_full.jsonl",
        &jsonl(&records),
    );
    assert!(result.completed);
    assert!(result.error.is_none());
}

#[test]
fn claude_model_output_after_completion_makes_error_stale() {
    let mut failure = claude_output("diagnostic");
    failure["isApiErrorMessage"] = json!(true);
    failure["apiErrorStatus"] = json!(502);
    let result = claude(&[
        claude_start(),
        failure,
        claude_end(),
        claude_output("later progress"),
    ]);
    assert!(!result.completed);
    assert!(!result.terminal);
    assert!(result.error.is_none());
}

#[test]
fn claude_nonterminal_error_keeps_only_structural_reason() {
    let mut failure = claude_output("account-specific diagnostic");
    failure["isApiErrorMessage"] = json!(true);
    failure["apiErrorStatus"] = json!(429);
    let result = claude(&[claude_start(), failure, claude_end()]);
    assert!(result.completed);
    assert!(!result.terminal);
    assert_eq!(
        result.error,
        Some((
            "api_error",
            2,
            Some(TIMESTAMP.parse().unwrap()),
            "api_error".into()
        ))
    );
}

#[test]
fn codex_completion_requires_timestamp() {
    let mut end = codex_event("task_complete", json!({}));
    end["timestamp"] = json!(null);
    let result = codex(&jsonl(&[codex_event("task_started", json!({})), end]));
    assert!(!result.completed);
}

#[test]
fn codex_pending_invalid_line_is_provisional() {
    let ended = jsonl(&[
        codex_event("task_started", json!({})),
        codex_event("task_complete", json!({})),
    ]);
    assert!(codex(&format!("{ended}{{pending")).completed);
    assert!(!codex(&format!("{ended}{{pending\n")).completed);
}

#[test]
fn codex_capacity_can_span_reverse_blocks_and_keeps_absolute_line() {
    let lines = jsonl(&[
        codex_event("task_started", json!({})),
        json!({"type": "unknown", "data": "x".repeat(140_000)}),
        codex_event(
            "error",
            json!({
                "message": "Selected model is at capacity. Please try a different model.",
                "codex_error_info": "server_overloaded"
            }),
        ),
        codex_event("task_complete", json!({})),
    ]);
    let result = codex(&format!("{{malformed-before-turn\n\n{lines}"));
    assert!(result.capacity);
    assert!(result.completed);
    assert_eq!(result.error.map(|(_, line, _, _)| line), Some(5));
}

#[test]
fn watchdog_unavailable_or_foreign_provider_file_has_no_judgment() {
    let home = TempDir::new().unwrap();
    let codex_root = home.path().join(".codex/sessions");
    let claude_root = home.path().join(".claude/projects");
    fs::create_dir_all(&codex_root).unwrap();
    fs::create_dir_all(&claude_root).unwrap();
    let foreign = claude_root.join("session.jsonl");
    fs::write(&foreign, jsonl(&[codex_event("task_complete", json!({}))])).unwrap();
    let folders = TranscriptFolders::new(home.path(), None);
    assert!(read(&folders, "codex", &foreign).is_none());
    assert!(read(&folders, "codex", &codex_root.join("missing.jsonl")).is_none());
    #[cfg(unix)]
    {
        let swapped = codex_root.join("swapped.jsonl");
        fs::write(&swapped, "{}\n").unwrap();
        assert!(read(&folders, "codex", &swapped).is_some());
        fs::remove_file(&swapped).unwrap();
        std::os::unix::fs::symlink(&foreign, &swapped).unwrap();
        assert!(read(&folders, "codex", &swapped).is_none());
    }
}

struct ActivityEvidence {
    latest_kind: Option<&'static str>,
    latest_timestamp: Option<DateTime<Utc>>,
    open_tool: bool,
    live: bool,
}

fn activity(source: &str, path: &str, records: &[Value], now: DateTime<Utc>) -> ActivityEvidence {
    let snapshot = fixture_snapshot(source, path, &jsonl(records));
    ActivityEvidence {
        latest_kind: snapshot.latest_activity_kind().map(|kind| match kind {
            WatchdogActivity::Reasoning => "reasoning",
            WatchdogActivity::Message => "message",
            WatchdogActivity::Tool => "tool",
            WatchdogActivity::UserInput => "user_input",
            WatchdogActivity::Other => "other",
        }),
        latest_timestamp: snapshot.latest_tail_timestamp(),
        open_tool: snapshot.has_open_tool_call(),
        live: snapshot.is_live_transcript_activity(now, TimeDelta::seconds(60)),
    }
}

fn activity_time(offset: i64) -> DateTime<Utc> {
    TIMESTAMP.parse::<DateTime<Utc>>().unwrap() + TimeDelta::seconds(offset)
}

fn grok_at(kind: &str, fields: Value, offset: i64) -> Value {
    let mut update = grok_update(kind, fields);
    update["timestamp"] = json!(activity_time(offset).timestamp());
    update
}

fn grok_activity(records: &[Value], now: DateTime<Utc>) -> ActivityEvidence {
    activity(
        "grok",
        ".grok/sessions/project/session/updates.jsonl",
        records,
        now,
    )
}

#[test]
fn activity_evicts_old_timestamps_and_tool_starts_from_the_eight_record_tail() {
    let mut records = vec![
        grok_at("tool_call", json!({"toolCallId": "old"}), 0),
        grok_at(
            "agent_thought_chunk",
            json!({"content": {"text": "thinking"}}),
            100,
        ),
        grok_at(
            "agent_message_chunk",
            json!({"content": {"text": "working"}}),
            60,
        ),
    ];
    let active = grok_activity(&records, activity_time(120));
    assert_eq!(active.latest_timestamp, Some(activity_time(100)));
    assert!(active.open_tool);
    assert!(active.live);

    records.extend((0..7).map(|_| {
        grok_at(
            "agent_message_chunk",
            json!({"content": {"text": "working"}}),
            60,
        )
    }));
    let stale = grok_activity(&records, activity_time(120));
    assert_eq!(stale.latest_timestamp, Some(activity_time(60)));
    assert!(!stale.open_tool);
    assert!(!stale.live, "activity at the idle cutoff is stale");
}

#[test]
fn grok_any_tool_update_or_new_turn_ends_stale_open_tool_activity() {
    let started = grok_at("tool_call", json!({"toolCallId": "first"}), 0);
    let now = activity_time(120);
    let open = grok_activity(std::slice::from_ref(&started), now);
    assert!(open.open_tool);
    assert!(open.live);

    let update = grok_at("tool_call_update", json!({"toolCallId": "other"}), 1);
    let closed = grok_activity(&[started.clone(), update], now);
    assert!(!closed.open_tool);
    assert!(!closed.live);

    let mut next = grok_update("user_message_chunk", json!({"content": {"text": "next"}}));
    next["timestamp"] = Value::Null;
    let cleared = grok_activity(&[started, next], now);
    assert_eq!(cleared.latest_timestamp, None);
    assert!(!cleared.open_tool);
    assert!(!cleared.live);
}

#[test]
fn agy_tool_activity_expires_at_the_timestamp_cutoff() {
    let records = [json!({
        "source": "MODEL",
        "type": "PLANNER_RESPONSE",
        "created_at": TIMESTAMP,
        "thinking": "run the tool",
        "tool_calls": [{"name": "list"}]
    })];
    let path = ".gemini/antigravity-cli/brain/session/.system_generated/logs/transcript_full.jsonl";
    let fresh = activity("agy", path, &records, activity_time(59));
    assert_eq!(fresh.latest_kind, Some("tool"));
    assert!(fresh.open_tool);
    assert!(fresh.live);
    let stale = activity("agy", path, &records, activity_time(60));
    assert!(!stale.live);
}

#[test]
fn codex_activity_uses_response_items_and_resets_on_turn_start() {
    let path = ".codex/sessions/rollout-session.jsonl";
    let now = activity_time(120);
    let reasoning = json!({
        "type": "response_item",
        "timestamp": TIMESTAMP,
        "payload": {"type": "reasoning"}
    });
    let records = [
        codex_event("task_started", json!({})),
        reasoning,
        codex_event("agent_message", json!({"message": "working"})),
    ];
    let current = activity("codex", path, &records, now);
    assert_eq!(current.latest_kind, Some("reasoning"));
    assert_eq!(current.latest_timestamp, Some(activity_time(0)));

    let mut records = records.to_vec();
    records.push(json!({
        "type": "response_item",
        "timestamp": TIMESTAMP,
        "payload": {"type": "function_call", "name": "list"}
    }));
    let tool = activity("codex", path, &records, now);
    assert_eq!(tool.latest_kind, Some("tool"));
    assert!(!tool.open_tool);
    assert!(!tool.live);

    records.push(codex_event("task_started", json!({})));
    let reset = activity("codex", path, &records, now);
    assert_eq!(reset.latest_kind, None);
    assert_eq!(reset.latest_timestamp, None);
}

#[test]
fn claude_and_droid_thinking_report_reasoning_even_without_valid_time() {
    let message = json!({"role": "assistant", "content": [{"type": "thinking"}]});
    for (source, path, record) in [
        (
            "claude",
            ".claude/projects/project/session.jsonl",
            json!({"type": "assistant", "message": message}),
        ),
        (
            "droid",
            ".factory/sessions/project/session.jsonl",
            json!({"type": "message", "message": message}),
        ),
    ] {
        let result = activity(source, path, &[record], activity_time(0));
        assert_eq!(result.latest_kind, Some("reasoning"), "{source}");
        assert_eq!(result.latest_timestamp, None);
        assert!(!result.open_tool);
        assert!(!result.live);
    }
}
