//! Wire projections shared by agent read tools.

use serde_json::{Map, Value, json};

pub(super) const LIVE_LINES: usize = 200;
const LIVE_CHARS: usize = 4096;
pub(super) const CAPTURE_CHARS: usize = 10_000;
const EXCERPT_LINES: usize = 20;

pub(super) fn failure(message: impl Into<String>) -> Value {
    json!({"success": false, "error": message.into()})
}

pub(super) fn liveness(run: &Value) -> Map<String, Value> {
    fields(
        run,
        &[
            "child_status",
            "wait_kind",
            "blocked_on_parent",
            "last_progress_at",
            "progress_age_seconds",
            "stall_suspected",
        ],
    )
}

fn fields(run: &Value, keys: &[&str]) -> Map<String, Value> {
    keys.iter()
        .map(|&key| (key.to_owned(), run[key].clone()))
        .collect()
}

struct Capture<'a> {
    id: &'a str,
    prefix: &'a str,
    text: &'a str,
    malformed: bool,
}

fn capture(run: &Value) -> Option<Capture<'_>> {
    let id = run["capture_id"].as_str().filter(|id| !id.is_empty())?;
    let result = run["result"].as_str().unwrap_or_default();
    let marker = format!("--- GOBBY TERMINAL CAPTURE {id} ---");
    let Some((prefix, remainder)) = result.split_once(&marker) else {
        return Some(Capture {
            id,
            prefix: "",
            text: result,
            malformed: true,
        });
    };
    let remainder = remainder.strip_prefix('\n').unwrap_or(remainder);
    let end = format!("\n--- END GOBBY TERMINAL CAPTURE {id} ---");
    let content = remainder
        .split_once(&end)
        .map_or(remainder, |(text, _)| text);
    let (first, tail) = content.split_once('\n').unwrap_or((content, ""));
    let text =
        if serde_json::from_str::<Value>(first).is_ok_and(|meta| meta.get("truncated").is_some()) {
            tail
        } else {
            content
        };
    Some(Capture {
        id,
        prefix,
        text,
        malformed: false,
    })
}

pub(super) fn capture_page(run: &Value, reference: &str, offset: usize, limit: usize) -> Value {
    let Some(capture) = capture(run) else {
        let mut answer = failure(format!("Agent run {reference} has no terminal capture"));
        answer["error_code"] = json!("capture_not_found");
        return answer;
    };
    let total = capture.text.chars().count();
    let content: String = capture.text.chars().skip(offset).take(limit).collect();
    let next = offset.saturating_add(content.chars().count());
    let mut page = json!({
        "success": !capture.malformed,
        "run_id": run["run_id"],
        "capture_id": capture.id,
        "total_chars": total,
        "offset": offset,
        "limit": limit,
        "content": content,
        "next_offset": (next < total).then_some(next),
    });
    if capture.malformed {
        page["error"] = json!("Agent capture start marker is missing");
        page["error_code"] = json!("capture_corrupt");
        page["malformed"] = json!(true);
    }
    page
}

pub(super) fn result_payload(
    run: &Value,
    include_prompt: bool,
    dirty_paths: Value,
    handoff: Option<&str>,
    sandbox: Value,
    recovery_pending: bool,
) -> Value {
    let preferred = handoff.map(str::trim).filter(|report| !report.is_empty());
    let stored = run["result"].as_str().filter(|report| !report.is_empty());
    let mut payload = liveness(run);
    payload.extend(fields(
        run,
        &[
            "run_id",
            "error",
            "provider",
            "model",
            "tool_calls_count",
            "turns_used",
            "started_at",
            "completed_at",
            "child_session_id",
            "terminal_reason",
        ],
    ));
    let dirty = dirty_paths
        .as_array()
        .is_some_and(|paths| !paths.is_empty());
    let status = match run["terminal_reason"].as_str() {
        Some("task_blocker") => json!("blocked"),
        Some("early_exit") => json!("incomplete"),
        _ if dirty && run["status"] == "success" => json!("incomplete"),
        _ => run["status"].clone(),
    };
    payload.extend([
        ("success".into(), json!(true)),
        ("recovery_pending".into(), json!(recovery_pending)),
        ("status".into(), status),
        (
            "result".into(),
            preferred.map_or_else(|| run["result"].clone(), |text| json!(text)),
        ),
        (
            "result_at".into(),
            if preferred.or(stored).is_some() {
                run.get("updated_at")
                    .filter(|stamp| !stamp.is_null())
                    .unwrap_or(&run["completed_at"])
                    .clone()
            } else {
                Value::Null
            },
        ),
        ("dirty_paths".into(), dirty_paths),
        ("live_output".into(), live_reference(run)),
    ]);
    if include_prompt {
        payload.insert("prompt".into(), run["prompt"].clone());
    }
    if let Some(grant) = run["resume_metadata_json"]
        .get("external_write_grant")
        .filter(|grant| grant.is_object())
    {
        payload.insert("external_write_grant".into(), grant.clone());
    }
    if !sandbox.is_null() {
        payload.insert("sandbox".into(), sandbox);
    }
    if let Some(capture) = capture(run) {
        result_capture(&mut payload, capture, preferred);
    }
    Value::Object(payload)
}

fn result_capture(payload: &mut Map<String, Value>, capture: Capture<'_>, preferred: Option<&str>) {
    let total = capture.text.chars().count();
    let (truncated, excerpt_lines) = if capture.malformed {
        if preferred.is_none() {
            payload.insert("result".into(), json!(head(capture.text, CAPTURE_CHARS)));
        }
        (total > CAPTURE_CHARS, 0)
    } else if let Some(report) = preferred.or_else(|| {
        let prefix = capture.prefix.trim_end();
        (!prefix.is_empty()).then_some(prefix)
    }) {
        let bounded = head(report, CAPTURE_CHARS);
        payload.insert("result".into(), json!(bounded));
        (report.len() > bounded.len(), 0)
    } else {
        let all = lines(capture.text);
        let excerpt = all[all.len().saturating_sub(EXCERPT_LINES)..]
            .iter()
            .map(|line| line.trim_end_matches(line_break))
            .collect::<Vec<_>>()
            .join("\n");
        let header = format!("--- Last {EXCERPT_LINES} lines of terminal output ---\n");
        let bounded = tail(&excerpt, CAPTURE_CHARS - header.len());
        payload.insert("result".into(), json!(format!("{header}{bounded}")));
        (false, lines(bounded).len())
    };
    let mut reference = json!({
        "capture_id": capture.id,
        "total_chars": total,
        "excerpt_lines": excerpt_lines,
        "prefix_truncated": truncated,
        "retrieval_tool": "get_agent_capture",
    });
    if capture.malformed {
        reference["malformed"] = json!(true);
    }
    payload.insert("capture".into(), reference);
}

pub(super) fn live_reference(run: &Value) -> Value {
    let mut reference = json!({
        "available": true,
        "source": "terminal_snapshot",
        "ordering": "oldest_to_newest",
        "line_limit": LIVE_LINES,
        "char_limit": LIVE_CHARS,
        "retrieval_tool": "get_agent_live_output",
    });
    match run["status"].as_str() {
        Some("success" | "cancelled" | "timeout" | "error") => {
            unavailable(&mut reference, "run_terminal");
        }
        status if run["terminal_id"].as_str().is_none_or(str::is_empty) => {
            unavailable(
                &mut reference,
                if status == Some("pending") {
                    "terminal_not_ready"
                } else {
                    "terminal_unavailable"
                },
            );
        }
        _ => {}
    }
    reference
}

pub(super) fn unavailable(reference: &mut Value, reason: &str) {
    reference["available"] = json!(false);
    reference["reason"] = json!(reason);
}

pub(super) fn live_tail(reference: &mut Value, snapshot: &str, backend: bool) {
    let all = lines(snapshot);
    let line_limited = all.len() > LIVE_LINES;
    let first = all[..all.len().saturating_sub(LIVE_LINES)]
        .iter()
        .map(|line| line.len())
        .sum::<usize>();
    let selected = &snapshot[first..];
    let content = tail(selected, LIVE_CHARS);
    let char_limited = content.len() < selected.len();
    reference["content"] = json!(content);
    reference["char_count"] = json!(content.chars().count());
    reference["line_count"] = json!(lines(content).len());
    reference["truncated"] = json!(line_limited || char_limited || backend);
    reference["truncation"] =
        json!({"line_limit": line_limited, "char_limit": char_limited, "backend": backend});
}

/// The remote store supplies a snapshot by rejoining its most recent reported lines.
pub(super) fn reported_tail(reference: &mut Value, text: &str) {
    let rows = lines(text);
    let start = rows.len().saturating_sub(LIVE_LINES + 1);
    let snapshot = rows[start..]
        .iter()
        .map(|line| line.trim_end_matches(line_break))
        .collect::<Vec<_>>()
        .join("\n");
    live_tail(reference, &snapshot, false);
}

fn head(text: &str, chars: usize) -> &str {
    text.char_indices()
        .nth(chars)
        .map_or(text, |(end, _)| &text[..end])
}

fn tail(text: &str, chars: usize) -> &str {
    text.char_indices()
        .rev()
        .nth(chars)
        .map_or(text, |(start, ch)| &text[start + ch.len_utf8()..])
}

fn line_break(ch: char) -> bool {
    matches!(
        ch,
        '\n' | '\r' | '\x0b' | '\x0c' | '\x1c'..='\x1e' | '\u{85}' | '\u{2028}' | '\u{2029}'
    )
}

/// Python's splitlines with each terminator retained, including a single CRLF terminator.
fn lines(text: &str) -> Vec<&str> {
    let mut result = Vec::new();
    let mut start = 0;
    let mut chars = text.char_indices().peekable();
    while let Some((index, ch)) = chars.next() {
        if line_break(ch) {
            let mut end = index + ch.len_utf8();
            if ch == '\r' && chars.next_if(|(_, next)| *next == '\n').is_some() {
                end += 1;
            }
            result.push(&text[start..end]);
            start = end;
        }
    }
    if start < text.len() {
        result.push(&text[start..]);
    }
    result
}
