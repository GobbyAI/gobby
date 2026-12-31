//! Last-turn judgments over provider-written transcript structure.

use super::{TailCursor, TranscriptFolders, decode_record, file_identity, object_record};
use crate::transcripts::raw_read::reverse_positioned_lines;
use chrono::{DateTime, TimeDelta, Utc};
use serde_json::Value;
use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::Path;

#[path = "watchdog/providers.rs"]
mod providers;

const TAIL_LIMIT: usize = 8;

/// Structural location of a provider event. Line numbers begin at one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WatchdogEvent {
    pub line: usize,
    pub timestamp: Option<DateTime<Utc>>,
}

/// Latest turn marker in the transcript.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WatchdogTurn {
    Started,
    Completed,
    Aborted,
}

/// Latest activity classified from provider record structure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WatchdogActivity {
    Reasoning,
    Message,
    Tool,
    UserInput,
    Other,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TailKind {
    Other,
    ToolCall,
    ToolUpdate,
}

impl TailKind {
    fn from_payload(payload: &str) -> Self {
        match payload {
            "tool_call" => Self::ToolCall,
            "tool_call_update" | "tool_result" => Self::ToolUpdate,
            _ => Self::Other,
        }
    }
}

/// Provider-reported failure classification.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProviderErrorKind {
    ApiError,
    Capacity,
    Retry,
    Terminal,
}

/// A structural error with a bounded diagnostic reason for the recovery caller.
pub struct WatchdogProviderError {
    pub kind: ProviderErrorKind,
    pub event: WatchdogEvent,
    reason: String,
    structural_reason_len: usize,
}

impl WatchdogProviderError {
    /// Diagnostic for the caller. A terminal error may contain provider text.
    pub fn reason(&self) -> &str {
        &self.reason
    }

    /// Provider classification and status, safe to store in durable recovery state.
    pub fn structural_reason(&self) -> &str {
        &self.reason[..self.structural_reason_len]
    }
}

/// The information needed to judge whether the latest turn can be acted on.
#[derive(Default)]
pub struct WatchdogSnapshot {
    verified: Option<(String, std::path::PathBuf)>,
    verified_file: Option<((u64, u64), u64, std::time::SystemTime)>,
    started: Option<WatchdogEvent>,
    turn: Option<(WatchdogTurn, WatchdogEvent)>,
    latest_output: Option<usize>,
    error: Option<WatchdogProviderError>,
    malformed: bool,
    activity: Option<WatchdogActivity>,
    tail: VecDeque<(WatchdogEvent, TailKind)>,
    agy: bool,
}

impl WatchdogSnapshot {
    /// Whether this scan came from the verified reader for this provider and path.
    pub fn verified_for(&self, source: &str, path: &Path) -> bool {
        self.verified
            .as_ref()
            .is_some_and(|(provider, transcript)| provider == source && transcript == path)
    }

    pub fn latest_turn(&self) -> Option<(WatchdogTurn, WatchdogEvent)> {
        self.turn
    }

    /// Absolute transcript line of the latest model output in scope.
    pub fn latest_model_output_line(&self) -> Option<usize> {
        self.latest_output
    }

    pub fn latest_activity_kind(&self) -> Option<WatchdogActivity> {
        self.activity
    }

    pub fn latest_tail_timestamp(&self) -> Option<DateTime<Utc>> {
        self.tail
            .iter()
            .filter_map(|(event, _)| event.timestamp)
            .max()
    }

    pub fn has_open_tool_call(&self) -> bool {
        self.tail
            .iter()
            .rev()
            .find(|(_, kind)| *kind != TailKind::Other)
            .is_some_and(|(_, kind)| *kind == TailKind::ToolCall)
    }

    /// AGY tool starts remain subject to the idle timeout.
    pub fn is_live_transcript_activity(&self, now: DateTime<Utc>, idle: TimeDelta) -> bool {
        (!self.agy && self.has_open_tool_call())
            || self
                .latest_tail_timestamp()
                .is_some_and(|stamp| now - stamp < idle)
    }

    pub fn current_provider_error(&self) -> Option<&WatchdogProviderError> {
        self.error.as_ref().filter(|error| {
            self.started
                .is_none_or(|start| start.line < error.event.line)
                && self
                    .latest_output
                    .is_none_or(|output| output <= error.event.line)
        })
    }

    pub fn conclusive_completion(&self) -> bool {
        self.turn.is_some_and(|(kind, event)| {
            kind == WatchdogTurn::Completed
                && event.timestamp.is_some()
                && self.latest_output.is_none_or(|output| output <= event.line)
                && !self.malformed
        })
    }

    pub fn conclusive_terminal(&self) -> bool {
        self.conclusive_completion()
            && self.current_provider_error().zip(self.turn).is_some_and(
                |(error, (_, completed))| {
                    error.kind == ProviderErrorKind::Terminal && error.event.line <= completed.line
                },
            )
    }

    pub fn conclusive_capacity(&self) -> bool {
        matches!(
            (self.started, self.error.as_ref(), self.turn),
            (Some(start), Some(error), Some((WatchdogTurn::Completed, end)))
                if error.kind == ProviderErrorKind::Capacity
                    && start.line < error.event.line
                    && error.event.line < end.line
                    && !self.malformed
        )
    }

    /// Compare fresh provider evidence with the transcript version that selected the retry.
    pub fn same_capacity_episode(&self, current: &Self) -> bool {
        self.verified_file.is_some()
            && self.verified == current.verified
            && self.verified_file == current.verified_file
            && self.conclusive_capacity()
            && current.conclusive_capacity()
            && self.latest_turn() == current.latest_turn()
            && self.current_provider_error().map(|error| error.event)
                == current.current_provider_error().map(|error| error.event)
            && current.current_provider_error().is_some()
    }

    fn observe(&mut self, provider: Source, line: usize, data: &Value) {
        let record = match providers::classify(provider, data) {
            Ok(Some(record)) => record,
            Ok(None) => return,
            Err(()) => {
                self.malformed = true;
                return;
            }
        };
        let event = WatchdogEvent {
            line,
            timestamp: record.timestamp,
        };
        if let Some(kind) = record.turn {
            if kind == WatchdogTurn::Started {
                if provider.seek_turn_start() {
                    *self = Self::default();
                }
                self.started = Some(event);
            }
            self.turn = Some((kind, event));
        }
        if record.model_output {
            self.latest_output = Some(line);
        }
        if let Some(activity) = record.activity {
            self.activity = Some(activity);
        }
        if let Some(kind) = record.tail {
            if self.tail.len() == TAIL_LIMIT {
                self.tail.pop_front();
            }
            self.tail.push_back((event, kind));
        }
        if let Some((kind, mut reason)) = record.error {
            let structural_reason_len = reason.len();
            if !record.error_detail.is_empty() {
                reason.push_str(": ");
                reason.push_str(&record.error_detail);
            }
            self.error = Some(WatchdogProviderError {
                kind,
                event,
                reason,
                structural_reason_len,
            });
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Source {
    Claude,
    Codex,
    Droid,
    Grok,
    Agy,
}

impl Source {
    fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "claude" => Self::Claude,
            "codex" => Self::Codex,
            "droid" => Self::Droid,
            "grok" => Self::Grok,
            "agy" => Self::Agy,
            _ => return None,
        })
    }

    fn seek_turn_start(self) -> bool {
        matches!(self, Self::Claude | Self::Codex | Self::Grok)
    }
}

/// Read a confined local transcript on a blocking thread. An unavailable or
/// changed file, unsupported provider, or failed read returns no judgment.
pub async fn read_watchdog(
    folders: &TranscriptFolders,
    source: &str,
    path: &Path,
) -> Option<WatchdogSnapshot> {
    let folders = folders.clone();
    let source = source.to_owned();
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || read_watchdog_blocking(&folders, &source, &path))
        .await
        .ok()
        .flatten()
}

fn read_watchdog_blocking(
    folders: &TranscriptFolders,
    source: &str,
    path: &Path,
) -> Option<WatchdogSnapshot> {
    let provider = Source::from_name(source)?;
    let cursor = TailCursor::at_eof(folders, source, Some(path)).ok()?;
    let mut file = cursor.open().ok()?;
    let opened = file.metadata().ok()?;
    cursor.check(&opened, cursor.offset()).ok()?;
    let mut snapshot = scan(&mut file, provider, opened.len()).ok()?;
    let current = TailCursor::at_eof(folders, source, Some(path)).ok()?;
    let fresh = current.open().ok()?.metadata().ok()?;
    if file_identity(&fresh) != file_identity(&opened)
        || fresh.len() != opened.len()
        || fresh.modified().ok()? != opened.modified().ok()?
    {
        return None;
    }
    snapshot.verified = Some((source.to_owned(), path.to_path_buf()));
    snapshot.verified_file = Some((
        file_identity(&opened),
        opened.len(),
        opened.modified().ok()?,
    ));
    Some(snapshot)
}

fn scan(file: &mut File, provider: Source, length: u64) -> io::Result<WatchdogSnapshot> {
    let start = if provider.seek_turn_start() {
        reverse_positioned_lines(&mut *file)?
            .find_map(|entry| match entry {
                Ok((offset, raw)) => object_record(&raw)
                    .filter(|record| providers::starts_turn(provider, record))
                    .map(|_| Ok(offset)),
                Err(error) => Some(Err(error)),
            })
            .transpose()?
            .unwrap_or_default()
    } else {
        0
    };
    // Count physical lines before the selected turn without decoding its prefix.
    file.seek(SeekFrom::Start(0))?;
    let mut reader = BufReader::new(file.take(length));
    let mut line = count_prefix_lines(&mut reader, start)?;
    let mut snapshot = WatchdogSnapshot {
        agy: provider == Source::Agy,
        ..WatchdogSnapshot::default()
    };
    let mut raw = Vec::new();
    while reader.read_until(b'\n', &mut raw)? != 0 {
        line += 1;
        if !raw.iter().all(u8::is_ascii_whitespace) {
            match decode_record(&raw) {
                Ok(data) if data.is_object() => snapshot.observe(provider, line, &data),
                Err(_) if provider == Source::Codex && !raw.ends_with(b"\n") => {}
                _ => snapshot.malformed = true,
            }
        }
        raw.clear();
    }
    Ok(snapshot)
}

fn count_prefix_lines(reader: &mut impl BufRead, mut bytes: u64) -> io::Result<usize> {
    let mut lines = 0;
    while bytes != 0 {
        let buffer = reader.fill_buf()?;
        if buffer.is_empty() {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        let count = bytes.min(buffer.len() as u64) as usize;
        lines += buffer[..count]
            .iter()
            .filter(|byte| **byte == b'\n')
            .count();
        reader.consume(count);
        bytes -= count as u64;
    }
    Ok(lines)
}
