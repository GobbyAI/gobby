//! Bounded event bodies for the run-detail projection.

use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use serde_json::{Value, json};

use super::{resolve, trusted_live_violation_log, trusted_log};

// These are the existing Python run-detail response bounds.
const EVENT_LIMIT: usize = 100;
const COMMAND_CHARS: usize = 2048;
const TAIL_BYTES: u64 = 16 * 1024 * 1024;

pub(crate) fn recent_events(raw: &Value, home: &Path) -> Vec<Value> {
    let retention = resolve(&home.join("logs").join("sandbox-violations"));
    let log = trusted_live_violation_log(Some(raw), home)
        .or_else(|| trusted_log(raw.get("retained_violation_path"), &retention, |_| true));
    if let Some((_, file)) = log {
        return read_events(file.get()).unwrap_or_default();
    }
    stored_events(raw.get("recent_violations"))
}

pub(super) fn stored_events(events: Option<&Value>) -> Vec<Value> {
    events
        .and_then(Value::as_array)
        .map_or_else(Vec::new, |events| {
            events[events.len().saturating_sub(EVENT_LIMIT)..]
                .iter()
                .cloned()
                .map(clip_command)
                .collect()
        })
}

pub(super) fn read_events(mut file: &std::fs::File) -> std::io::Result<Vec<Value>> {
    let end = file.seek(SeekFrom::End(0))?;
    let start = end.saturating_sub(TAIL_BYTES);
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    file.take(end - start).read_to_end(&mut bytes)?;
    let mut lines = bytes.split(|byte| *byte == b'\n');
    if start > 0 {
        lines.next();
    }
    let mut events: Vec<_> = lines
        .rev()
        .filter_map(|line| serde_json::from_str::<Value>(&String::from_utf8_lossy(line)).ok())
        .take(EVENT_LIMIT)
        .map(clip_command)
        .collect();
    events.reverse();
    Ok(events)
}

fn clip_command(mut event: Value) -> Value {
    let Some(command) = event.get("command").and_then(Value::as_str) else {
        return event;
    };
    if let Some((index, _)) = command.char_indices().nth(COMMAND_CHARS) {
        let length = command.chars().count();
        event["command"] = json!(&command[..index]);
        event["command_length"] = json!(length);
        event["command_truncated"] = json!(true);
    }
    event
}
