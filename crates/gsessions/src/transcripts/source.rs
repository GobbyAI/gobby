use std::path::Path;

use serde_json::Value;

const SOURCE_SAMPLE_LINES: usize = 64;

#[derive(Debug, PartialEq, Eq)]
pub struct TranscriptSource {
    pub effective: String,
    pub detected: Option<String>,
}

pub fn detect_source_from_path(path: &Path) -> Option<&'static str> {
    let contains = |parts: &[&str]| {
        parts
            .iter()
            .all(|part| path.iter().any(|component| component == *part))
    };
    if contains(&[".claude", "projects"]) {
        Some("claude")
    } else if contains(&[".codex", "sessions"])
        || path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| {
                name.starts_with("rollout-") && name.to_ascii_lowercase().ends_with(".jsonl")
            })
    {
        Some("codex")
    } else if contains(&[".grok", "sessions"]) {
        Some("grok")
    } else if contains(&[".factory", "sessions"]) {
        Some("droid")
    } else if contains(&[".gemini", "antigravity-cli", "brain"]) {
        Some("agy")
    } else {
        None
    }
}

pub fn resolve_effective_source(
    stored_source: Option<&str>,
    path: Option<&Path>,
    lines: &[&str],
) -> Option<TranscriptSource> {
    let detected = path.and_then(detect_source_from_path).or_else(|| {
        lines.iter().take(SOURCE_SAMPLE_LINES).find_map(|line| {
            let record = serde_json::from_str(line).ok()?;
            detect_source_from_record(&record)
        })
    });
    let effective = detected
        .or(stored_source.filter(|source| !source.is_empty()))
        .unwrap_or("claude");
    Some(TranscriptSource {
        effective: effective.to_owned(),
        detected: detected.map(str::to_owned),
    })
}

fn detect_source_from_record(record: &Value) -> Option<&'static str> {
    if record["params"]["update"].get("sessionUpdate").is_some() {
        return Some("grok");
    }
    let kind = record["type"].as_str();
    if kind == Some("session_start") && record["version"].as_f64() == Some(2.0) {
        return Some("droid");
    }
    if record["payload"].is_object()
        && matches!(
            kind,
            Some("response_item" | "event_msg" | "session_meta" | "turn_context")
        )
    {
        return Some("codex");
    }
    let message = &record["message"];
    if message.get("role").is_some()
        || message.get("content").is_some()
        || matches!(kind, Some("assistant" | "summary" | "system"))
        || (kind == Some("user") && message.is_object())
    {
        return Some("claude");
    }
    None
}
