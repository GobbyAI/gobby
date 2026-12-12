use chrono::DateTime;
use gobby_core::admission::py_strip;
use serde_json::{Map, Value, json};

use super::parser::{format_timestamp, text};
use super::protocol::{ParsedToolEvent, TranscriptRecord};

pub(super) fn events(
    raw: &Map<String, Value>,
    payload: &Map<String, Value>,
    cwd: Option<&str>,
) -> Option<impl Iterator<Item = TranscriptRecord>> {
    if text(payload, "type") != Some("item_completed") {
        return None;
    }
    let item = payload.get("item")?.as_object()?;
    if text(item, "type") != Some("FileChange") || text(item, "status") != Some("completed") {
        return None;
    }
    let id = text(item, "id").filter(|id| !py_strip(id).is_empty())?;
    let changes = item.get("changes")?.as_object()?;
    let timestamp = DateTime::parse_from_rfc3339(text(raw, "timestamp")?)
        .ok()
        .map(format_timestamp)?;
    Some(
        changes
            .iter()
            .filter_map(move |(path, change)| {
                let change = change.as_object()?;
                if py_strip(path).is_empty() || text(change, "type") != Some("add") {
                    return None;
                }
                let content = text(change, "content")?;
                let mut arguments = Map::from_iter([
                    ("file_path".into(), Value::from(path.as_str())),
                    ("content".into(), Value::from(content)),
                ]);
                if let Some(cwd) = cwd {
                    arguments.insert("cwd".into(), cwd.into());
                }
                let call_id = format!("codex-file-add:{id}:{path}");
                Some(["begin", "end"].map(|phase| {
                    TranscriptRecord::ToolEvent(ParsedToolEvent {
                        phase: phase.into(),
                        call_id: Some(call_id.clone()),
                        tool: Some("write".into()),
                        arguments: arguments.clone(),
                        timestamp: timestamp.clone(),
                        raw_json: raw.clone(),
                        result: (phase == "end").then(|| json!({"success": true})),
                        ..ParsedToolEvent::default()
                    })
                }))
            })
            .flatten(),
    )
}
