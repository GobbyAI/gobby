use super::{Provider, TailCursor, TranscriptFolders, settled_record};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use std::fs;
use tempfile::TempDir;

const TIMESTAMP: &str = "2026-07-22T12:00:00Z";

#[derive(Debug, Default)]
struct Judgment {
    completed: bool,
    terminal: bool,
    capacity: bool,
    error: Option<(&'static str, usize, Option<DateTime<Utc>>, String)>,
}

// Project the existing raw-tail completion judgment until the watchdog entry point exists.
fn judgment(source: &str, relative: &str, transcript: &str) -> Judgment {
    let home = TempDir::new().unwrap();
    let path = home.path().join(relative);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, transcript).unwrap();
    let folders = TranscriptFolders::new(home.path(), None);
    let cursor = TailCursor::at_eof(&folders, source, Some(&path)).unwrap();
    let records = cursor.tail_records(None, None).unwrap();
    let provider = match source {
        "claude" => Some(Provider::Claude),
        "codex" => Some(Provider::Codex),
        "grok" => Some(Provider::Grok),
        _ => None,
    };
    Judgment {
        completed: provider
            .and_then(|provider| {
                records
                    .iter()
                    .rev()
                    .find_map(|record| settled_record(provider, record))
            })
            .unwrap_or(false),
        ..Judgment::default()
    }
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
        ".grok/sessions/project/session/events.jsonl",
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
        ".gemini/antigravity-cli/brain/session/trajectory.jsonl",
        &jsonl(&records),
    );
    assert!(result.completed);
    assert!(result.error.is_none());
}
