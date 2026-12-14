//! The turn-interrupt fact (workflows/turn_interrupt_observer.py:21-34), derived from the
//! provider transcript (sessions/transcript_interrupt.py:23-197).

use serde_json::{Map, Value};
use uuid::Uuid;

use super::ObserverResult;
use super::reads::{ObserverRead, ObserverReads, ReadDeadline};
use super::values::{Scratch, byte_lines, json_object};
use crate::event::{HookEvent, HookEventType, SessionSource};

const INTERRUPT_VARIABLE: &str = "turn_interrupt_initiated";
/// sessions/transcript_interrupt.py:18.
const TRANSCRIPT_TAIL_BYTES: u64 = 256 * 1024;
/// sessions/transcript_cursor.py:64-65.
const CLAUDE_INTERRUPT_PREFIX: &str = "[Request interrupted by user";
const CLAUDE_USER_REJECTED: &str = "user-rejected";

pub(super) async fn observe(
    reads: &dyn ObserverReads,
    event: &HookEvent,
    variables: &Map<String, Value>,
    session_id: Uuid,
) -> ObserverResult {
    // turn_interrupt_observer.py:12-18, 29-30.
    if !matches!(
        event.event_type,
        HookEventType::AfterAgent | HookEventType::Stop | HookEventType::StopFailure
    ) {
        return ObserverResult::Unchanged;
    }
    let interrupted = match turn_interrupt_initiated(reads, event, session_id).await {
        Ok(Some(interrupted)) => interrupted,
        Ok(None) => return ObserverResult::Failed,
        Err(ReadDeadline) => return ObserverResult::Deadline,
    };
    let mut scratch = Scratch::new(variables);
    scratch.set(INTERRUPT_VARIABLE, interrupted);
    scratch.finish()
}

/// `turn_interrupt_initiated(event.source, data.get("transcript_path"))`
/// (transcript_interrupt.py:186-197). `None` is Python's uncaught `Path(non_str)` TypeError,
/// which the dispatcher records as an observer failure.
async fn turn_interrupt_initiated(
    reads: &dyn ObserverReads,
    event: &HookEvent,
    session_id: Uuid,
) -> Result<Option<bool>, ReadDeadline> {
    let codex = match event.source {
        SessionSource::Claude => false,
        SessionSource::Codex => true,
        _ => return Ok(Some(false)),
    };
    let records = match event.data.get("transcript_path") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::String(path)) => tail_records(reads, session_id, path).await?,
        Some(_) => return Ok(None),
    };
    Ok(Some(if codex {
        codex_turn_interrupt_initiated(&records)
    } else {
        claude_turn_interrupt_initiated(&records)
    }))
}

/// `_tail_records` (transcript_interrupt.py:23-50). The tail bound and the partial-first-line
/// drop belong to the reader; a failed or absent read is no records.
async fn tail_records(
    reads: &dyn ObserverReads,
    session_id: Uuid,
    path: &str,
) -> Result<Vec<Map<String, Value>>, ReadDeadline> {
    if path
        .trim_matches(crate::normalize::pyre::py_isspace)
        .is_empty()
    {
        return Ok(Vec::new());
    }
    match reads
        .transcript(session_id, path, Some(TRANSCRIPT_TAIL_BYTES))
        .await
    {
        ObserverRead::Available(text) => Ok(byte_lines(&text)
            .into_iter()
            .filter_map(json_object)
            .collect()),
        ObserverRead::Missing | ObserverRead::Unavailable => Ok(Vec::new()),
        ObserverRead::Deadline => Err(ReadDeadline),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClaudeKind {
    Assistant,
    Interrupt,
    Other,
    Prompt,
}

fn claude_content(record: &Map<String, Value>) -> Option<&Value> {
    record.get("message")?.as_object()?.get("content")
}

/// Python `str(block.get("text", "")).startswith(prefix)`: a non-string text renders as its
/// repr, which never starts with `[Request`.
fn text_starts_interrupt(block: &Map<String, Value>) -> bool {
    block
        .get("text")
        .and_then(Value::as_str)
        .is_some_and(|text| text.starts_with(CLAUDE_INTERRUPT_PREFIX))
}

/// `_claude_record_kind` (transcript_interrupt.py:57-82).
fn claude_record_kind(record: &Map<String, Value>) -> Option<ClaudeKind> {
    match record.get("type").and_then(Value::as_str) {
        Some("assistant") => return Some(ClaudeKind::Assistant),
        Some("user") => {}
        _ => return None,
    }
    if record.get("toolDenialKind").and_then(Value::as_str) == Some(CLAUDE_USER_REJECTED) {
        return Some(ClaudeKind::Interrupt);
    }
    match claude_content(record) {
        Some(Value::String(content)) => Some(if content.starts_with(CLAUDE_INTERRUPT_PREFIX) {
            ClaudeKind::Interrupt
        } else {
            ClaudeKind::Prompt
        }),
        Some(Value::Array(content)) => {
            let text_blocks: Vec<&Map<String, Value>> = content
                .iter()
                .filter_map(Value::as_object)
                .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
                .collect();
            if text_blocks.iter().any(|block| text_starts_interrupt(block)) {
                return Some(ClaudeKind::Interrupt);
            }
            if content
                .iter()
                .filter_map(Value::as_object)
                .any(|block| block.get("type").and_then(Value::as_str) == Some("tool_result"))
            {
                return None;
            }
            Some(if text_blocks.is_empty() {
                ClaudeKind::Other
            } else {
                ClaudeKind::Prompt
            })
        }
        _ => Some(ClaudeKind::Other),
    }
}

/// `_claude_turn_interrupt_initiated` (transcript_interrupt.py:85-97).
fn claude_turn_interrupt_initiated(records: &[Map<String, Value>]) -> bool {
    let kinds: Vec<ClaudeKind> = records
        .iter()
        .rev()
        .filter_map(claude_record_kind)
        .collect();
    for (index, kind) in kinds.iter().enumerate() {
        match kind {
            ClaudeKind::Assistant => continue,
            ClaudeKind::Interrupt => return true,
            ClaudeKind::Prompt => {
                return kinds.get(index + 1) == Some(&ClaudeKind::Interrupt);
            }
            ClaudeKind::Other => return false,
        }
    }
    false
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CodexMarker {
    Interrupt,
    Prompt,
}

/// `_codex_marker` (transcript_interrupt.py:124-134).
fn codex_marker(record: &Map<String, Value>) -> Option<CodexMarker> {
    let payload = record.get("payload")?.as_object()?;
    if record.get("type").and_then(Value::as_str) != Some("event_msg") {
        return None;
    }
    match payload.get("type").and_then(Value::as_str) {
        Some("turn_aborted") => Some(CodexMarker::Interrupt),
        Some("task_started") => Some(CodexMarker::Prompt),
        _ => None,
    }
}

fn ends_interrupt_then_prompt(markers: &[CodexMarker]) -> bool {
    markers.len() >= 2
        && markers[markers.len() - 2..] == [CodexMarker::Interrupt, CodexMarker::Prompt]
}

/// `_codex_turn_interrupt_initiated` (transcript_interrupt.py:137-156).
fn codex_turn_interrupt_initiated(records: &[Map<String, Value>]) -> bool {
    let markers: Vec<CodexMarker> = records.iter().filter_map(codex_marker).collect();
    if markers.contains(&CodexMarker::Prompt) {
        return ends_interrupt_then_prompt(&markers);
    }
    let fallback: Vec<CodexMarker> = records
        .iter()
        .filter_map(|record| {
            codex_marker(record).or_else(|| {
                let payload = record.get("payload")?.as_object()?;
                (record.get("type").and_then(Value::as_str) == Some("response_item")
                    && payload.get("type").and_then(Value::as_str) == Some("message")
                    && payload.get("role").and_then(Value::as_str) == Some("user"))
                .then_some(CodexMarker::Prompt)
            })
        })
        .collect();
    ends_interrupt_then_prompt(&fallback)
}
