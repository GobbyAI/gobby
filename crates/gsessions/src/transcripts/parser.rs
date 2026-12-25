use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::{DateTime, SecondsFormat, Utc};
use gobby_core::admission::{is_py_space, json_decode_error, py_strip};
use gobby_core::files_home::held_folder::HeldFolder;
use gobby_core::json::{self, Json};
use serde_json::{Map, Value};
use unicode_properties::{GeneralCategory, UnicodeGeneralCategory};

use super::protocol::{ParseEvent, ParsedAdjustment, ParsedMessage, TokenUsage, TranscriptRecord};
use super::raw_read::TranscriptFile;
use super::{agy, claude, codex, droid, grok};

pub(super) fn read_tail(
    reader: &mut (impl Read + Seek),
    max_bytes: u64,
) -> io::Result<(u64, Vec<u8>)> {
    let size = reader.seek(SeekFrom::End(0))?;
    let start = size.saturating_sub(max_bytes);
    reader.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    reader.take(max_bytes).read_to_end(&mut bytes)?;
    Ok((start, bytes))
}

pub(super) fn byte_lines(mut bytes: &[u8]) -> impl Iterator<Item = &[u8]> {
    std::iter::from_fn(move || {
        if bytes.is_empty() {
            return None;
        }
        let Some(end) = bytes.iter().position(|byte| matches!(byte, b'\r' | b'\n')) else {
            return Some(std::mem::take(&mut bytes));
        };
        let (line, rest) = bytes.split_at(end);
        let newline_len = if rest.starts_with(b"\r\n") { 2 } else { 1 };
        bytes = &rest[newline_len..];
        Some(line)
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum CliFormat {
    Claude,
    Codex,
    Droid,
    Grok,
    Agy,
}

impl CliFormat {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Droid => "droid",
            Self::Grok => "grok",
            Self::Agy => "agy",
        }
    }
}

pub(super) struct ParserContext {
    pub(super) session_id: Option<String>,
    pub(super) path: Option<PathBuf>,
    folder: Option<Arc<HeldFolder>>,
    clock: Box<dyn Fn() -> DateTime<Utc> + Send>,
}

impl ParserContext {
    /// The transcript being parsed, for the files read beside it.
    pub(super) fn file(&self) -> Option<TranscriptFile<'_>> {
        Some(TranscriptFile {
            path: self.path.as_deref()?,
            folder: self.folder.as_ref(),
        })
    }

    pub(super) fn timestamp(&self, value: Option<&str>) -> String {
        if let Some(value) = value {
            if let Ok(timestamp) = DateTime::parse_from_rfc3339(value) {
                return format_timestamp(timestamp);
            }
            if let Ok(timestamp) =
                chrono::NaiveDateTime::parse_from_str(value, "%Y-%m-%dT%H:%M:%S%.f")
            {
                let resolution = if timestamp.and_utc().timestamp_subsec_micros() == 0 {
                    "%Y-%m-%dT%H:%M:%S"
                } else {
                    "%Y-%m-%dT%H:%M:%S%.6f"
                };
                return timestamp.format(resolution).to_string();
            }
        }
        format_timestamp((self.clock)())
    }

    pub(super) fn message_id(&self, provider: &str, index: usize) -> Option<String> {
        self.session_id
            .as_deref()
            .filter(|id| !id.is_empty())
            .map(|session| format!("{session}:{provider}:{index}"))
    }

    fn diagnostic_prefix(&self, index: usize) -> String {
        let session = self
            .session_id
            .as_deref()
            .filter(|id| !id.is_empty())
            .unwrap_or("unknown");
        let session = json::quote(session, true);
        let session = &session[1..session.len() - 1];
        let timestamp = self.timestamp(None);
        format!("[{timestamp}] line:{index} session:{session}")
    }

    pub(super) fn unknown_block_diagnostic(
        &self,
        index: usize,
        label: &str,
        record: &Map<String, Value>,
    ) -> String {
        let prefix = self.diagnostic_prefix(index);
        let label = json::quote(label, true);
        let label = &label[1..label.len() - 1];
        let mut keys: Vec<_> = record.keys().cloned().collect();
        keys.sort_unstable();
        let keys = Json::Array(keys.into_iter().map(Json::Str).collect());
        let keys =
            json::dumps(&keys, json::PYTHON).expect("JSON string arrays are always encodable");
        format!("{prefix} — Unknown block type: {label} keys:{keys}")
    }
}

pub(super) fn format_timestamp<Tz: chrono::TimeZone>(timestamp: DateTime<Tz>) -> String {
    let resolution = if timestamp.timestamp_subsec_micros() == 0 {
        SecondsFormat::Secs
    } else {
        SecondsFormat::Micros
    };
    timestamp.to_rfc3339_opts(resolution, false)
}

pub(super) fn message(
    index: usize,
    role: &str,
    content_type: &str,
    content: impl Into<Value>,
    timestamp: &str,
    raw: &Map<String, Value>,
) -> ParsedMessage {
    ParsedMessage {
        index,
        role: role.into(),
        content_type: content_type.into(),
        content: content.into(),
        timestamp: timestamp.into(),
        raw_json: raw.clone(),
        ..ParsedMessage::default()
    }
}

pub(super) fn text<'a>(raw: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    raw.get(key)?.as_str()
}

pub(crate) fn dump_json(value: &Value, style: gobby_core::json::Style) -> String {
    gobby_core::json::dumps(&value.into(), style).unwrap_or_else(|_| value.to_string())
}

pub(super) fn unknown_content(block_type: &str, raw: &Map<String, Value>) -> String {
    for key in ["text", "content"] {
        match raw.get(key) {
            Some(Value::String(text)) => return text.clone(),
            Some(value) if !value.is_null() => {
                return dump_json(value, gobby_core::json::CANONICAL);
            }
            _ => {}
        }
    }
    format!("[unsupported block: {block_type}]")
}

pub(crate) fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(number) => number.as_f64().is_some_and(|number| number != 0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(value) => !value.is_empty(),
        Value::Object(value) => !value.is_empty(),
    }
}

pub(super) fn integer(value: &Value) -> Option<i64> {
    match value {
        Value::Number(number) => number.as_i64().or_else(|| {
            let number = number.as_f64()?.trunc();
            (number >= i64::MIN as f64 && number < -(i64::MIN as f64)).then_some(number as i64)
        }),
        Value::String(number) => parse_decimal(py_strip(number)),
        Value::Bool(value) => Some(i64::from(*value)),
        _ => None,
    }
}

pub(crate) fn parse_decimal(number: &str) -> Option<i64> {
    if number.is_ascii() {
        return number.parse().ok();
    }
    fn is_digit(code: u32) -> bool {
        char::from_u32(code)
            .is_some_and(|character| character.general_category() == GeneralCategory::DecimalNumber)
    }
    let mut ascii = String::with_capacity(number.len());
    for (index, character) in number.chars().enumerate() {
        if index == 0 && matches!(character, '+' | '-') {
            ascii.push(character);
            continue;
        }
        let code = character as u32;
        if !is_digit(code) {
            return None;
        }
        // Nd digits appear in ascending blocks of ten. Some blocks are adjacent.
        let mut start = code;
        while start > 0 && is_digit(start - 1) {
            start -= 1;
        }
        ascii.push(char::from(b'0' + ((code - start) % 10) as u8));
    }
    ascii.parse().ok()
}

/// The observed reasoning effort (Python `sessions/reasoning_effort.py:28`).
pub fn observed_reasoning_effort(raw: &Map<String, Value>) -> Option<String> {
    let mut sources = vec![raw];
    sources.extend(
        [
            "launch_metadata",
            "launchMetadata",
            "config",
            "configuration",
        ]
        .into_iter()
        .filter_map(|key| raw.get(key)?.as_object()),
    );
    if text(raw, "type") == Some("turn_context") {
        sources.extend(raw.get("payload").and_then(Value::as_object));
    }
    for keys in [
        ["effective_reasoning_effort", "effectiveReasoningEffort"].as_slice(),
        &[
            "requested_reasoning_effort",
            "requestedReasoningEffort",
            "reasoning_effort",
            "reasoningEffort",
            "model_reasoning_effort",
            "effort",
        ],
    ] {
        for source in &sources {
            if let Some(level) = keys.iter().find_map(|key| {
                let value = source.get(*key)?;
                let level = value.as_str().or_else(|| value.get("level")?.as_str())?;
                let level = py_strip(level);
                (!level.is_empty()).then_some(level)
            }) {
                return Some(level.into());
            }
        }
    }
    None
}

enum Provider {
    Claude,
    Codex(codex::Parser),
    Droid(droid::Parser),
    Grok,
    Agy(agy::Parser),
}

/// A transcript line with its zero-based position in the original source.
#[derive(Clone, Copy, Debug)]
pub struct RawLine<'a> {
    pub text: &'a str,
    pub raw_line_no: usize,
}

pub struct TranscriptParser {
    format: CliFormat,
    context: ParserContext,
    provider: Provider,
}

impl TranscriptParser {
    pub fn new(
        format: CliFormat,
        session_id: Option<&str>,
        transcript_path: Option<&Path>,
        clock: impl Fn() -> DateTime<Utc> + Send + 'static,
    ) -> Self {
        let context = ParserContext {
            session_id: session_id.map(str::to_owned),
            path: transcript_path.map(Path::to_path_buf),
            folder: None,
            clock: Box::new(clock),
        };
        let provider = match format {
            CliFormat::Claude => Provider::Claude,
            CliFormat::Codex => Provider::Codex(codex::Parser::default()),
            CliFormat::Droid => Provider::Droid(droid::Parser::default()),
            CliFormat::Grok => Provider::Grok,
            CliFormat::Agy => Provider::Agy(agy::Parser::default()),
        };
        Self {
            format,
            context,
            provider,
        }
    }

    /// Reads the files beside the transcript through `folder`, the folder held for it.
    pub(crate) fn in_folder(mut self, folder: Option<&Arc<HeldFolder>>) -> Self {
        self.context.folder = folder.cloned();
        self
    }

    pub(super) fn fresh_scan(&self) -> Self {
        Self::new(
            self.format,
            self.context.session_id.as_deref(),
            self.context.path.as_deref(),
            Utc::now,
        )
        .in_folder(self.context.folder.as_ref())
    }

    pub(super) fn format(&self) -> CliFormat {
        self.format
    }

    pub fn parse_lines(&mut self, text: &str, start_index: usize) -> Vec<TranscriptRecord> {
        let mut records: Vec<_> = self
            .parse_events(text, start_index)
            .into_iter()
            .flat_map(|event| event.records)
            .collect();
        for adjustment in self.finalize() {
            let Some(message) = records.iter_mut().find_map(|record| match record {
                TranscriptRecord::Message(message) if message.index == adjustment.parsed_index => {
                    Some(message)
                }
                _ => None,
            }) else {
                continue;
            };
            match adjustment.field.as_str() {
                "usage" => {
                    message.usage = serde_json::from_value::<TokenUsage>(adjustment.value).ok()
                }
                "context_used_tokens" => message.context_used_tokens = adjustment.value.as_i64(),
                _ => {}
            }
        }
        records
    }

    pub fn parse_events(&mut self, text: &str, start_index: usize) -> Vec<ParseEvent> {
        let lines = text
            .split_inclusive('\n')
            .enumerate()
            .map(|(raw_line_no, text)| RawLine { text, raw_line_no });
        self.parse_positioned_events(lines, start_index)
    }

    /// Parse lines with their source positions. Byte offsets are relative to the supplied text.
    pub fn parse_positioned_events<'a>(
        &mut self,
        lines: impl IntoIterator<Item = RawLine<'a>>,
        start_index: usize,
    ) -> Vec<ParseEvent> {
        self.start_positioned();
        let mut events = Vec::new();
        let mut index = start_index;
        let mut offset = 0;
        for (ordinal, RawLine { text, raw_line_no }) in lines.into_iter().enumerate() {
            if matches!(self.format, CliFormat::Grok) {
                index = start_index.saturating_add(ordinal);
            }
            events.extend(self.parse_positioned_line(text, raw_line_no, Some(offset), &mut index));
            offset += text.len() as u64;
        }
        events
    }

    pub(crate) fn start_positioned(&mut self) {
        if let Provider::Droid(parser) = &mut self.provider {
            parser.start(&self.context);
        }
    }

    pub(crate) fn parse_positioned_line(
        &mut self,
        line: &str,
        line_no: usize,
        byte_offset: Option<u64>,
        index: &mut usize,
    ) -> Option<ParseEvent> {
        if py_strip(line).is_empty() {
            return None;
        }
        let mut event = ParseEvent {
            byte_offset,
            raw_line_no: line_no,
            parsed_index: *index,
            parser_safe: true,
            ..ParseEvent::default()
        };
        let decoded = self.decode_line(line, *index);
        if let Some(raw) = decoded.as_ref() {
            match &mut self.provider {
                Provider::Claude => claude::parse(raw, &self.context, &mut event),
                Provider::Codex(parser) => parser.parse(raw, &self.context, &mut event),
                Provider::Droid(parser) => parser.parse(raw, &self.context, &mut event),
                Provider::Grok => grok::parse(raw, &self.context, &mut event),
                Provider::Agy(parser) => parser.parse(raw, &self.context, &mut event),
            }
        } else if matches!(self.format, CliFormat::Agy) {
            *index = index.saturating_add(1);
        }
        for record in &mut event.records {
            if let TranscriptRecord::Message(message) = record {
                message.index = *index;
                message
                    .source
                    .get_or_insert_with(|| self.format.name().into());
                message.source_line.get_or_insert(line_no);
                message
                    .source_ref
                    .get_or_insert_with(|| line_no.to_string());
                *index = index.saturating_add(1);
            } else if matches!(self.format, CliFormat::Agy) {
                *index = index.saturating_add(1);
            }
        }
        (matches!(self.format, CliFormat::Grok)
            || (matches!(self.format, CliFormat::Agy) && decoded.is_none())
            || !event.records.is_empty()
            || !event.codex_exec_outcomes.is_empty()
            || !event.codex_mcp_calls.is_empty())
        .then_some(event)
    }

    pub fn finalize(&mut self) -> Vec<ParsedAdjustment> {
        match &mut self.provider {
            Provider::Droid(parser) => parser.finalize(),
            _ => Vec::new(),
        }
    }

    pub fn snapshot_state(&self) -> Value {
        match &self.provider {
            Provider::Codex(parser) => parser.snapshot_state(),
            Provider::Droid(parser) => parser.snapshot_state(),
            Provider::Agy(parser) => parser.snapshot_state(),
            _ => Value::Object(Map::new()),
        }
    }

    pub fn hydrate_state(&mut self, state: &Value) {
        match &mut self.provider {
            Provider::Codex(parser) => parser.hydrate_state(state),
            Provider::Droid(parser) => parser.hydrate_state(state),
            Provider::Agy(parser) => parser.hydrate_state(state),
            _ => {}
        }
    }

    fn decode_line(&self, line: &str, index: usize) -> Option<Map<String, Value>> {
        let (partial, detail) = match serde_json::from_str::<Value>(line) {
            Ok(Value::Object(record)) => return Some(record),
            Ok(_) => (false, "Line is not a JSON object".to_owned()),
            Err(_) => {
                let (position, reason) = json_decode_error(line).unwrap_or((0, "Expecting value"));
                let prefix: String = line.chars().take(position).collect();
                let line_no = prefix.bytes().filter(|&byte| byte == b'\n').count() + 1;
                let column = prefix
                    .rsplit('\n')
                    .next()
                    .map_or(1, |suffix| suffix.chars().count() + 1);
                let near_end = position
                    >= line
                        .trim_end_matches(is_py_space)
                        .chars()
                        .count()
                        .saturating_sub(2);
                let partial = py_strip(line).starts_with(['{', '[', '"'])
                    && (reason == "Unterminated string starting at"
                        || (near_end
                            && (reason == "Expecting ',' delimiter"
                                || (reason == "Expecting value"
                                    && prefix
                                        .trim_end_matches(is_py_space)
                                        .ends_with(['{', '[', ':', ','])))));
                (
                    partial,
                    format!("{reason}: line {line_no} column {column} (char {position})"),
                )
            }
        };
        // The line can hold anything a user typed: log its position and size only.
        let size = line.len();
        let prefix = self.context.diagnostic_prefix(index);
        let kind = if partial { "truncated" } else { "non_json" };
        let diagnostic = format!("{prefix} — Malformed line ({kind}): {detail} ({size} bytes)");
        macro_rules! emit {
            ($target:literal) => {
                if partial {
                    tracing::info!(target: $target, "{diagnostic}");
                } else {
                    tracing::debug!(target: $target, "{diagnostic}");
                }
            };
        }
        match self.format {
            CliFormat::Claude => emit!("gobby.parser_error.claude"),
            CliFormat::Codex => emit!("gobby.parser_error.codex"),
            CliFormat::Droid => emit!("gobby.parser_error.droid"),
            CliFormat::Grok => emit!("gobby.parser_error.grok"),
            CliFormat::Agy => emit!("gobby.parser_error.agy"),
        }
        None
    }
}
