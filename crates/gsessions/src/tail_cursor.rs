//! Dormant read-only transcript cursors and turn observation.
//!
//! The behavior is Python's `transcript_cursor.py` and `transcript_interrupt.py`. A
//! transcript opens only inside its source's own folder, which stays held while the cursor
//! lives, and only as a regular file, so a symbolic link is refused where Python follows it.
//! On platforms without device and inode numbers a replaced file is noticed only when it is
//! shorter than the cursor's position.

use std::fs::{File, Metadata};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use chrono::{DateTime, NaiveDateTime, Utc};
use serde_json::Value;

use crate::transcript_service::expand_user;
use crate::transcripts::index::file_identity;
use crate::transcripts::paths::TranscriptFolders;
use crate::transcripts::raw_read::{ConfinedPrimary, TranscriptReferenceError};

const TURN_STATE_TAIL_BYTES: usize = 64 * 1024;
const PROMPT_TAIL_BYTES: usize = 256 * 1024;
const CLAUDE_INTERRUPT_PREFIX: &str = "[Request interrupted by user";
const CLAUDE_USER_REJECTED: &str = "user-rejected";
const CLAUDE_LOCAL_COMMAND_PREFIXES: [&str; 2] = ["<command-name>", "<local-command-"];
const GROK_EVENTS_FILENAME: &str = "events.jsonl";

#[path = "tail_cursor/watchdog.rs"]
mod watchdog;
pub use watchdog::{
    ProviderErrorKind, WatchdogActivity, WatchdogEvent, WatchdogProviderError, WatchdogSnapshot,
    WatchdogTurn, read_watchdog,
};

#[cfg(test)]
#[path = "tail_cursor/watchdog_tests.rs"]
mod watchdog_tests;

/// Why a cursor could not open or continue reading a transcript.
#[derive(Debug, thiserror::Error)]
pub enum CursorError {
    #[error("Transcript cursor not available")]
    Unavailable,
    #[error("session has no transcript path")]
    NoPath,
    /// The path is not a transcript of its source's own folder.
    #[error("transcript is outside its source's folder")]
    Refused,
    #[error("transcript is unavailable: {0}")]
    Open(#[source] io::Error),
    #[error("transcript became unavailable: {0}")]
    Read(#[source] io::Error),
    #[error("transcript was replaced")]
    Replaced,
    #[error("transcript was truncated")]
    Truncated,
}

/// A fresh-record cursor pinned to one transcript identity.
pub struct TailCursor {
    /// The transcript, its folder held.
    transcript: ConfinedPrimary,
    /// The file read, in the transcript's folder: the transcript itself or a file beside it.
    file: PathBuf,
    identity: (u64, u64),
    offset: u64,
    buffer: Vec<u8>,
    /// The file ended inside a record when the cursor opened; the rest of that record
    /// is history and is skipped.
    discard_partial: bool,
}

impl TailCursor {
    /// Opens a cursor at the current end of a readable transcript of `source`.
    pub fn at_eof(
        folders: &TranscriptFolders,
        source: &str,
        path: Option<&Path>,
    ) -> Result<Self, CursorError> {
        let path = expand_path(given_path(path)?);
        Self::beside(folders, source, &path, path.clone())
    }

    /// Opens a cursor at the current end of `file`, a file in the folder of `transcript`, a
    /// transcript of `source`.
    fn beside(
        folders: &TranscriptFolders,
        source: &str,
        transcript: &Path,
        file: PathBuf,
    ) -> Result<Self, CursorError> {
        let transcript = folders
            .confine(source, transcript)
            .map_err(confinement_error)?;
        let opened = transcript
            .file()
            .open_beside(&file)
            .map_err(CursorError::Open)?;
        let (identity, offset, discard_partial) = inspect_end(opened).map_err(CursorError::Open)?;
        Ok(Self {
            transcript,
            file,
            identity,
            offset,
            buffer: Vec::new(),
            discard_partial,
        })
    }

    /// A new open of the file by name in the held folder.
    fn open(&self) -> io::Result<File> {
        self.transcript.file().open_beside(&self.file)
    }

    pub fn offset(&self) -> u64 {
        self.offset
    }

    /// Returns each complete JSON object record appended since the last read.
    pub fn fresh_records(&mut self) -> Result<Vec<Value>, CursorError> {
        let chunk = self.read_appended()?;
        let mut fresh = chunk.as_slice();
        if self.discard_partial {
            let Some(newline) = fresh.iter().position(|byte| *byte == b'\n') else {
                return Ok(Vec::new());
            };
            fresh = &fresh[newline + 1..];
            self.discard_partial = false;
        }
        self.buffer.extend_from_slice(fresh);
        let Some(last) = self.buffer.iter().rposition(|byte| *byte == b'\n') else {
            return Ok(Vec::new());
        };
        let partial = self.buffer.split_off(last + 1);
        let complete = std::mem::replace(&mut self.buffer, partial);
        Ok(complete
            .split(|byte| *byte == b'\n')
            .filter_map(object_record)
            .collect())
    }

    /// Returns the complete JSON object records in the last `max_bytes` of the file.
    /// `required_key` skips lines without that text. A caller still checks the parsed
    /// key, because content can contain the same text.
    pub fn tail_records(
        &self,
        max_bytes: Option<usize>,
        required_key: Option<&str>,
    ) -> Result<Vec<Value>, CursorError> {
        self.open()
            .and_then(|file| {
                read_tail(
                    file,
                    max_bytes.unwrap_or(TURN_STATE_TAIL_BYTES),
                    required_key,
                )
            })
            .map_err(CursorError::Read)
    }

    /// Returns the latest Claude prompt when it was consumed from the queue. File order
    /// decides, because assistant timestamps can precede their writes.
    pub fn latest_queued_prompt(&self) -> Result<Option<(String, DateTime<Utc>)>, CursorError> {
        let records = self.tail_records(Some(PROMPT_TAIL_BYTES), Some("promptSource"))?;
        let latest = records
            .iter()
            .rev()
            .find(|record| record["type"] == "user" && record.get("promptSource").is_some());
        Ok(latest.and_then(|record| {
            let id = record["promptId"]
                .as_str()
                .filter(|id| !id.trim().is_empty())?;
            if record["promptSource"] != "queued" {
                return None;
            }
            Some((id.to_owned(), stored_time(&record["timestamp"])?))
        }))
    }

    /// Returns when the latest Claude user row was a local slash command. Claude writes
    /// a meta caveat row before the command; meta rows are skipped.
    pub fn latest_local_command_at(&self) -> Result<Option<DateTime<Utc>>, CursorError> {
        let records = self.tail_records(None, None)?;
        Ok(records
            .iter()
            .rev()
            .find(|record| record["type"] == "user" && record["isMeta"] != true)
            .filter(|record| claude_local_command(record))
            .and_then(|record| stored_time(&record["timestamp"])))
    }

    /// Whether newly appended records contain the provider's compaction record.
    pub fn saw_fresh_compacted(&mut self, source: &str) -> Result<bool, CursorError> {
        let kind = match source {
            "codex" => "compacted",
            "droid" => "compaction_state",
            _ => return Ok(false),
        };
        Ok(self
            .fresh_records()?
            .iter()
            .any(|record| record["type"] == kind))
    }

    /// Reads what was appended. The name is opened afresh in the held folder before and
    /// after the read, so a file replaced under the same name is noticed.
    fn read_appended(&mut self) -> Result<Vec<u8>, CursorError> {
        let metadata = |file: &File| file.metadata().map_err(CursorError::Read);
        let mut file = self.open().map_err(CursorError::Read)?;
        self.check(&metadata(&file)?, self.offset)?;
        let mut chunk = Vec::new();
        file.seek(SeekFrom::Start(self.offset))
            .and_then(|_| file.read_to_end(&mut chunk))
            .map_err(CursorError::Read)?;
        let end = self.offset + chunk.len() as u64;
        self.check(&metadata(&file)?, end)?;
        self.check(&metadata(&self.open().map_err(CursorError::Read)?)?, end)?;
        self.offset = end;
        Ok(chunk)
    }

    fn check(&self, metadata: &Metadata, minimum_size: u64) -> Result<(), CursorError> {
        if file_identity(metadata) != self.identity {
            return Err(CursorError::Replaced);
        }
        if metadata.len() < minimum_size {
            return Err(CursorError::Truncated);
        }
        Ok(())
    }
}

/// The provider state an observer tracks.
#[derive(Clone, Copy)]
pub enum TurnObservation {
    Interrupt,
    Settled,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Provider {
    Claude,
    Codex,
    Grok,
}

/// A provider-aware, read-only turn probe.
pub struct TurnObserver {
    cursor: TailCursor,
    provider: Provider,
    observation: TurnObservation,
    /// The Grok turn that was open when the probe started has ended. It stays true when
    /// a later turn starts, because goal mode starts one within milliseconds.
    delivery_turn_ended: bool,
}

impl TurnObserver {
    /// Opens a probe, or returns none for a provider that records no turn state.
    pub fn open(
        folders: &TranscriptFolders,
        source: &str,
        path: Option<&Path>,
        observation: TurnObservation,
    ) -> Result<Option<Self>, CursorError> {
        let (provider, cursor) = match source {
            "claude" => (Provider::Claude, TailCursor::at_eof(folders, source, path)?),
            "codex" => (Provider::Codex, TailCursor::at_eof(folders, source, path)?),
            "grok" => {
                let transcript = expand_path(given_path(path)?);
                if transcript.file_name().is_none() {
                    return Err(CursorError::NoPath);
                }
                let events = transcript.with_file_name(GROK_EVENTS_FILENAME);
                let cursor = TailCursor::beside(folders, source, &transcript, events)?;
                (Provider::Grok, cursor)
            }
            _ => return Ok(None),
        };
        Ok(Some(Self {
            cursor,
            provider,
            observation,
            delivery_turn_ended: false,
        }))
    }

    /// Whether the turn was interrupted since the last call, or has settled. None means
    /// the transcript shows no turn or can no longer be read.
    pub fn observe(&mut self) -> Option<bool> {
        match self.observation {
            TurnObservation::Interrupt => {
                let records = self.cursor.fresh_records().ok()?;
                Some(
                    records
                        .iter()
                        .any(|record| interrupt_record(self.provider, record)),
                )
            }
            TurnObservation::Settled => {
                let records = self.cursor.tail_records(None, None).ok()?;
                records
                    .iter()
                    .rev()
                    .find_map(|record| settled_record(self.provider, record))
            }
        }
    }

    /// The byte position of the Grok settled-turn probe, when present.
    pub fn offset(&self) -> Option<u64> {
        self.is_grok_settled().then(|| self.cursor.offset())
    }

    /// Whether the Grok turn armed at delivery has ended since the probe opened.
    pub fn delivery_turn_recorded(&mut self) -> Option<bool> {
        if !self.is_grok_settled() {
            return None;
        }
        if !self.delivery_turn_ended {
            self.delivery_turn_ended = self
                .cursor
                .fresh_records()
                .is_ok_and(|records| records.iter().any(|record| record["type"] == "turn_ended"));
        }
        Some(self.delivery_turn_ended)
    }

    fn is_grok_settled(&self) -> bool {
        self.provider == Provider::Grok && matches!(self.observation, TurnObservation::Settled)
    }
}

/// Reduces interruption evidence already present in a processor batch.
pub fn lifecycle_interrupt_from_lines(source: Option<&str>, lines: &[String]) -> bool {
    latest_lifecycle_interrupt(source, lines).unwrap_or(false)
}

/// Whether the last turn marker in `lines` is an interrupt, or `None` without a marker.
pub(crate) fn latest_lifecycle_interrupt(source: Option<&str>, lines: &[String]) -> Option<bool> {
    let mut records = lines
        .iter()
        .rev()
        .filter_map(|line| object_record(line.as_bytes()));
    match source {
        Some("claude") => records.find_map(|record| claude_lifecycle_interrupt(&record)),
        Some("codex") => records
            .find_map(|record| codex_marker(&record))
            .map(|marker| marker == Marker::Interrupt),
        _ => None,
    }
}

fn given_path(path: Option<&Path>) -> Result<&Path, CursorError> {
    path.filter(|path| !path.to_string_lossy().trim().is_empty())
        .ok_or(CursorError::NoPath)
}

/// A missing or unreadable transcript is unavailable, as before confinement; any other
/// refusal names no path.
fn confinement_error(error: TranscriptReferenceError) -> CursorError {
    match error {
        TranscriptReferenceError::Missing => CursorError::Open(io::ErrorKind::NotFound.into()),
        TranscriptReferenceError::Unreadable(error) => CursorError::Open(error),
        TranscriptReferenceError::NoTranscript
        | TranscriptReferenceError::OutsideRoots
        | TranscriptReferenceError::ForeignMachine => CursorError::Refused,
    }
}

fn expand_path(path: &Path) -> PathBuf {
    path.to_str()
        .map_or_else(|| path.to_path_buf(), expand_user)
}

/// The file's identity, its size, and whether it ends inside a record.
fn inspect_end(mut file: File) -> io::Result<((u64, u64), u64, bool)> {
    let metadata = file.metadata()?;
    let mut partial = false;
    if metadata.len() > 0 {
        let mut last = [0];
        file.seek(SeekFrom::End(-1))?;
        partial = file.read(&mut last)? == 0 || last[0] != b'\n';
    }
    Ok((file_identity(&metadata), metadata.len(), partial))
}

fn read_tail(
    mut file: File,
    max_bytes: usize,
    required_key: Option<&str>,
) -> io::Result<Vec<Value>> {
    let start = file
        .seek(SeekFrom::End(0))?
        .saturating_sub(max_bytes as u64);
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let mut tail = bytes.as_slice();
    if start > 0 {
        let Some(newline) = tail.iter().position(|byte| *byte == b'\n') else {
            return Ok(Vec::new());
        };
        tail = &tail[newline + 1..];
    }
    Ok(tail
        .split(|byte| matches!(byte, b'\n' | b'\r'))
        // An escaped key needs decoding before it can be compared.
        .filter(|line| {
            required_key.is_none_or(|key| contains(line, key.as_bytes()) || contains(line, b"\\u"))
        })
        .filter_map(object_record)
        .collect())
}

fn contains(line: &[u8], text: &[u8]) -> bool {
    text.is_empty() || line.windows(text.len()).any(|window| window == text)
}

fn object_record(line: &[u8]) -> Option<Value> {
    decode_record(line).ok().filter(Value::is_object)
}

fn decode_record(line: &[u8]) -> serde_json::Result<Value> {
    serde_json::from_slice(line)
}

/// A stored ISO time in UTC. A time without an offset is UTC.
fn stored_time(value: &Value) -> Option<DateTime<Utc>> {
    let text = value.as_str()?;
    DateTime::parse_from_rfc3339(text)
        .map(|time| time.to_utc())
        .or_else(|_| {
            NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S%.f").map(|time| time.and_utc())
        })
        .ok()
}

/// A Claude user record's string content, or the text of each of its text blocks.
fn claude_texts(record: &Value) -> Vec<&str> {
    match &record["message"]["content"] {
        Value::String(text) => vec![text],
        Value::Array(blocks) => blocks
            .iter()
            .filter(|block| block["type"] == "text")
            .map(|block| block["text"].as_str().unwrap_or_default())
            .collect(),
        _ => Vec::new(),
    }
}

fn has_interrupt_text(record: &Value) -> bool {
    claude_texts(record)
        .iter()
        .any(|text| text.starts_with(CLAUDE_INTERRUPT_PREFIX))
}

fn claude_interrupt(record: &Value) -> bool {
    record["toolDenialKind"] == CLAUDE_USER_REJECTED || has_interrupt_text(record)
}

fn claude_local_command(record: &Value) -> bool {
    claude_texts(record).first().is_some_and(|text| {
        let text = text.trim_start();
        CLAUDE_LOCAL_COMMAND_PREFIXES
            .iter()
            .any(|prefix| text.starts_with(prefix))
    })
}

fn interrupt_record(provider: Provider, record: &Value) -> bool {
    match provider {
        Provider::Claude => record["type"] == "user" && claude_interrupt(record),
        Provider::Codex => codex_marker(record) == Some(Marker::Interrupt),
        Provider::Grok => record["type"] == "turn_ended" && record["outcome"] == "cancelled",
    }
}

/// Whether this record shows that the last turn ended, or none when it says nothing
/// about turns. A Claude local command is written outside turns.
fn settled_record(provider: Provider, record: &Value) -> Option<bool> {
    let kind = record["type"].as_str()?;
    match (provider, kind) {
        (Provider::Claude, "system") => (record["subtype"] == "turn_duration").then_some(true),
        (Provider::Claude, "assistant") => Some(false),
        (Provider::Claude, "user") if claude_interrupt(record) => Some(true),
        (Provider::Claude, "user") => (!claude_local_command(record)).then_some(false),
        (Provider::Codex, "event_msg") => match record["payload"]["type"].as_str()? {
            "task_complete" | "turn_aborted" => Some(true),
            "task_started" => Some(false),
            _ => None,
        },
        (Provider::Grok, "turn_ended") => Some(true),
        (Provider::Grok, "turn_started") => Some(false),
        _ => None,
    }
}

/// Whether a Claude user record carries a whole-turn interruption, or none when it does
/// not decide. A tool denial alone is not an interruption of the turn.
fn claude_lifecycle_interrupt(record: &Value) -> Option<bool> {
    if record["type"] != "user" {
        return None;
    }
    if record["toolDenialKind"] == CLAUDE_USER_REJECTED {
        return Some(false);
    }
    (!claude_texts(record).is_empty()).then(|| has_interrupt_text(record))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Marker {
    Interrupt,
    Prompt,
}

fn codex_marker(record: &Value) -> Option<Marker> {
    if record["type"] != "event_msg" {
        return None;
    }
    match record["payload"]["type"].as_str()? {
        "turn_aborted" => Some(Marker::Interrupt),
        "task_started" => Some(Marker::Prompt),
        _ => None,
    }
}
