use std::collections::HashSet;
use std::fs;
use std::io::ErrorKind;
use std::path::Path;

use chrono::{DateTime, Utc};
use serde_json::json;

use crate::model::SessionRow;
use crate::reported_usage::collect_runs;
use crate::transcript_processing::{has_tokens, messages, subagent_usage, token_event};
use crate::transcripts::normalize::normalize_transcript_records;
use crate::transcripts::parser::{CliFormat, TranscriptParser};
use crate::transcripts::paths::find_supplemental_transcripts;
use crate::transcripts::reader::cli_format;
use crate::usage_ledger::{ReportedRun, TokenEvent};

use super::AuditError;

pub(super) struct Derived {
    pub events: Vec<TokenEvent>,
    pub runs: Vec<ReportedRun>,
    pub last_model: Option<String>,
}

pub(super) fn derive(row: &SessionRow, now: DateTime<Utc>) -> Result<Derived, AuditError> {
    let path = row
        .transcript_path
        .as_deref()
        .filter(|path| !path.is_empty())
        .map(Path::new)
        .ok_or_else(|| AuditError::Input(format!("Session {} has no transcript path", row.id)))?;
    let text = fs::read_to_string(path).map_err(|error| {
        if error.kind() == ErrorKind::NotFound {
            AuditError::Input(format!("Transcript not found: {}", path.display()))
        } else {
            AuditError::Input(format!("Could not read transcript {}", path.display()))
        }
    })?;
    let format = cli_format(&row.source);
    let session = row.id.to_string();
    let mut parser = TranscriptParser::new(format, Some(&session), Some(path), move || now);
    let records = normalize_transcript_records(format, parser.parse_lines(&text, 0));
    let mut last_model = None;
    let mut seen = HashSet::new();
    let mut events = Vec::new();
    for message in messages(&records) {
        if let Some(model) = &message.model {
            last_model = Some(model.clone());
        }
        let Some(usage) = message.usage.filter(has_tokens) else {
            continue;
        };
        let Some(key) = message.message_id.as_ref().filter(|key| !key.is_empty()) else {
            return Err(AuditError::Input(format!(
                "Session {} has token usage without a message id; the audit cannot key it",
                row.id
            )));
        };
        if seen.insert(key.clone()) {
            events.push(token_event(
                row,
                &row.source,
                message,
                usage,
                message.model.clone(),
                row.context_window,
                json!({"content_type": message.content_type}),
                now,
            ));
        }
    }
    for child in find_supplemental_transcripts("claude", path) {
        let Ok(bytes) = fs::read(&child) else {
            continue;
        };
        let text = String::from_utf8_lossy(&bytes);
        let stem = child.file_stem().unwrap_or_default().to_string_lossy();
        let agent = stem.strip_prefix("agent-").unwrap_or(&stem);
        let records = TranscriptParser::new(
            CliFormat::Claude,
            Some(&format!("{session}:{agent}")),
            Some(&child),
            move || now,
        )
        .parse_lines(&text, 0);
        events.extend(subagent_usage(row, agent, &records, now).filter(|event| {
            event
                .message_id
                .as_ref()
                .is_some_and(|key| seen.insert(key.clone()))
        }));
    }
    let runs = collect_runs(
        &row.source,
        &text,
        &records,
        path.into(),
        row.created_at,
        now,
    );
    Ok(Derived {
        events,
        runs,
        last_model,
    })
}
