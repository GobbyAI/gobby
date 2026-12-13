//! One bounded pass over a registered transcript, and the state a pass advances.
//!
//! A pass reads complete lines, reports what they show and only then commits. A failed
//! report leaves the registration as it was, so the next pass reads the same lines.

use std::fs::Metadata;
use std::io::{self, BufRead, BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime};

use chrono::Utc;
use gobby_core::domain_error::DomainError;
use serde_json::Value;
use uuid::Uuid;

use crate::processor::{ProcessorEvent, ProcessorHost};
use crate::tail_cursor::latest_lifecycle_interrupt;
use crate::transcripts::index::file_identity;
use crate::transcripts::index_sidecar::{
    ResumePoint, discard_index_sidecar, load_resume_point, persist_index_at,
};
use crate::transcripts::normalize::normalize_transcript_records;
use crate::transcripts::parser::{CliFormat, TranscriptParser};
use crate::transcripts::protocol::TranscriptRecord;
use crate::transcripts::raw_read::{ConfinedPrimary, TranscriptFile, regular_file_metadata};
use crate::transcripts::reader::cli_format;
use crate::transcripts::render::RenderState;

/// The bytes after which a pass stops, so a long catch-up yields between passes. A
/// single longer line is still read whole.
const CATCHUP_CHUNK_BYTES: u64 = 8 * 1024 * 1024;

/// The file a registration last read: its identity and modification time.
#[derive(Clone, Copy)]
struct FileState {
    identity: (u64, u64),
    modified: Option<SystemTime>,
}

impl FileState {
    fn of(metadata: &Metadata) -> Self {
        Self {
            identity: file_identity(metadata),
            modified: metadata.modified().ok(),
        }
    }

    fn replaced_by(self, current: Self) -> bool {
        self.identity != current.identity || current.modified < self.modified
    }
}

/// A turn whose final text the completion hook waits for.
pub(crate) struct Completion {
    pub(crate) expected: Option<String>,
    pub(crate) previous: Option<(String, String)>,
    pub(crate) stable_since: Duration,
}

#[derive(Default)]
pub(crate) struct Progress {
    file_state: Option<FileState>,
    pub(crate) mirror_start_offset: u64,
    pub(crate) offset: Option<u64>,
    pub(crate) message_index: Option<usize>,
    parser_state: Option<Value>,
    pub(crate) render: RenderState,
    pub(crate) restored_render: bool,
    pub(crate) completion: Option<Completion>,
    /// The last turn marker read is an interrupt that a later record may still replace,
    /// because the pass that read it stopped before the end of the transcript.
    held_interrupt: bool,
}

impl Progress {
    /// The progress of a transcript that starts over at `size` bytes.
    fn starting_at(size: u64) -> Self {
        Self {
            mirror_start_offset: size,
            ..Self::default()
        }
    }

    /// The progress of a new registration, resumed from the persisted index when it still
    /// describes the file. Reads the file, so its caller has checked ownership. A file
    /// outside `roots` counts as missing.
    pub(crate) fn open(
        path: &Path,
        roots: &[PathBuf],
        cache_dir: &Path,
        source: &str,
        session_id: Uuid,
    ) -> Self {
        let Ok(primary) = ConfinedPrimary::new(path.to_path_buf(), roots) else {
            return Self::default();
        };
        let Some(metadata) = regular_file_metadata(path) else {
            return Self::default();
        };
        let mut progress = Self::starting_at(metadata.len());
        progress.file_state = Some(FileState::of(&metadata));
        let format = cli_format(source);
        if let Ok(Some(resume)) =
            load_resume_point(primary.file(), cache_dir, format, &session_id.to_string())
        {
            progress.resume(resume);
        }
        progress
    }

    fn resume(&mut self, resume: ResumePoint) {
        self.offset = Some(resume.offset);
        self.message_index = resume.next_parser_index.checked_sub(1);
        self.parser_state = Some(resume.parser_state);
        self.restored_render = resume.render.is_some();
        self.render = resume.render.unwrap_or_default();
    }
}

/// One session's transcript. Its progress is lost with it, so a pass that outlives an
/// unregistration changes nothing that is still visible.
pub(crate) struct Registration {
    pub(crate) session_id: Uuid,
    pub(crate) path: PathBuf,
    pub(crate) source: String,
    /// Held for a whole pass, and for a whole turn completion.
    pub(crate) turn: tokio::sync::Mutex<()>,
    progress: Mutex<Progress>,
}

impl Registration {
    pub(crate) fn new(session_id: Uuid, path: PathBuf, source: String, progress: Progress) -> Self {
        Self {
            session_id,
            path,
            source,
            turn: tokio::sync::Mutex::new(()),
            progress: Mutex::new(progress),
        }
    }

    pub(crate) fn progress(&self) -> MutexGuard<'_, Progress> {
        self.progress.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

pub(crate) struct PassOutcome {
    /// False while a catch-up has bytes left.
    pub(crate) caught_up: bool,
    /// The pass closed an assistant group that a turn completion was waiting for.
    pub(crate) completed_turn: bool,
}

impl PassOutcome {
    const IDLE: Self = Self {
        caught_up: true,
        completed_turn: false,
    };
}

/// Runs one pass. The caller holds the registration's turn. With `at_eof`, a last line
/// without a newline counts once it is valid JSON. A transcript that is unreadable or
/// outside the host's transcript folders is left for a later pass. Each pass resolves the
/// folder again, since it may be made or replaced later, and opens only through that one.
pub(crate) async fn run_pass(
    host: &dyn ProcessorHost,
    cache_dir: &Path,
    registration: &std::sync::Arc<Registration>,
    at_eof: bool,
) -> Result<PassOutcome, DomainError> {
    let (file_state, offset) = {
        let progress = registration.progress();
        (progress.file_state, progress.offset.unwrap_or(0))
    };
    let (path, roots) = (registration.path.clone(), host.transcript_roots());
    let opened = blocking(move || {
        let primary = ConfinedPrimary::new(path, &roots).ok()?;
        let batch = read_batch(primary.file(), file_state, offset, at_eof).ok()?;
        Some((primary, batch))
    });
    let Some((primary, batch)) = opened.await? else {
        return Ok(PassOutcome::IDLE);
    };
    {
        let mut progress = registration.progress();
        if batch.reset {
            *progress = Progress::starting_at(batch.metadata.len());
        }
        progress.file_state = Some(FileState::of(&batch.metadata));
    }
    let format = cli_format(&registration.source);
    if batch.reset {
        let (path, cache) = (registration.path.clone(), cache_dir.to_path_buf());
        // A leftover index no longer matches the replaced file, so a failure is harmless.
        let _ = blocking(move || discard_index_sidecar(&path, &cache)).await?;
    }
    let session_id = registration.session_id;
    let interrupted_turn = |cursor| ProcessorEvent::EndInterruptedTurn {
        session_id,
        source: format!("{}.transcript", format.name()),
        cursor,
    };
    let held_interrupt = registration.progress().held_interrupt;
    if batch.lines.is_empty() {
        if held_interrupt {
            host.observe(interrupted_turn(batch.end)).await?;
            registration.progress().held_interrupt = false;
        }
        return Ok(PassOutcome::IDLE);
    }

    let _ = host.observe(ProcessorEvent::Revive(session_id)).await;
    let (end, caught_up, metadata) = (batch.end, batch.caught_up, batch.metadata);
    let parsing = registration.clone();
    let (parsed, primary) = blocking(move || {
        let parsed = parse_batch(&parsing, primary.file(), format, &batch.lines);
        (parsed, primary)
    })
    .await?;
    let interrupted = parsed.interrupted.unwrap_or(held_interrupt);
    if interrupted && caught_up {
        host.observe(interrupted_turn(end)).await?;
    }
    if parsed.has_activity {
        host.observe(ProcessorEvent::Touch(session_id)).await?;
    }

    let completed_turn = {
        let mut progress = registration.progress();
        progress.offset = Some(end);
        progress.message_index = parsed.last_message_index.or(progress.message_index);
        progress.parser_state = Some(parsed.parser_state);
        progress.render = parsed.render;
        progress.held_interrupt = interrupted && !caught_up;
        let completed_turn = parsed.closed_assistant && progress.completion.take().is_some();
        if parsed.has_user_input {
            progress.completion = None;
        }
        completed_turn
    };
    if end == metadata.len() {
        let (cache, session) = (cache_dir.to_path_buf(), session_id.to_string());
        // Without a current index a restart reads the transcript again.
        let _ =
            blocking(move || persist_index_at(primary.file(), &cache, format, &session, &metadata))
                .await?;
    }
    Ok(PassOutcome {
        caught_up,
        completed_turn,
    })
}

/// Runs file and parser work off the event loop.
pub(crate) async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, DomainError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(DomainError::internal)
}

struct Batch {
    /// The file as it was before the first read.
    metadata: Metadata,
    /// The file shrank or was replaced, so reading started over.
    reset: bool,
    lines: Vec<String>,
    end: u64,
    caught_up: bool,
}

fn read_batch(
    file: TranscriptFile<'_>,
    previous: Option<FileState>,
    offset: u64,
    at_eof: bool,
) -> io::Result<Batch> {
    let mut file = file.open()?;
    let metadata = file.metadata()?;
    let size = metadata.len();
    let reset = size < offset
        || previous.is_some_and(|previous| previous.replaced_by(FileState::of(&metadata)));
    let start = if reset { 0 } else { offset };
    file.seek(SeekFrom::Start(start))?;
    let mut reader = BufReader::new(file);
    let mut batch = Batch {
        metadata,
        reset,
        lines: Vec::new(),
        end: start,
        caught_up: false,
    };
    while batch.end - start < CATCHUP_CHUNK_BYTES {
        let mut line = Vec::new();
        let length = reader.read_until(b'\n', &mut line)?;
        let complete = line.ends_with(b"\n")
            || (at_eof && serde_json::from_slice::<serde::de::IgnoredAny>(&line).is_ok());
        if !complete {
            batch.caught_up = true;
            break;
        }
        batch.end += length as u64;
        batch
            .lines
            .push(String::from_utf8_lossy(&line).into_owned());
    }
    batch.caught_up |= batch.end >= size;
    Ok(batch)
}

struct ParsedBatch {
    parser_state: Value,
    render: RenderState,
    last_message_index: Option<usize>,
    /// Records that count as session activity; a title alone does not.
    has_activity: bool,
    has_user_input: bool,
    closed_assistant: bool,
    /// Whether the last turn marker is an interrupt; `None` without a marker.
    interrupted: Option<bool>,
}

fn parse_batch(
    registration: &Registration,
    file: TranscriptFile<'_>,
    format: CliFormat,
    lines: &[String],
) -> ParsedBatch {
    let (parser_state, mut render, start_index) = {
        let progress = registration.progress();
        (
            progress.parser_state.clone(),
            progress.render.clone(),
            progress.message_index.map_or(0, |index| index + 1),
        )
    };
    let session_id = registration.session_id.to_string();
    let mut parser = TranscriptParser::new(format, Some(&session_id), Some(file.path), Utc::now)
        .in_folder(file.folder);
    if let Some(state) = &parser_state {
        parser.hydrate_state(state);
    }
    let records =
        normalize_transcript_records(format, parser.parse_lines(&lines.concat(), start_index));
    let messages = || {
        records.iter().filter_map(|record| match record {
            TranscriptRecord::Message(message) => Some(message),
            TranscriptRecord::ToolEvent(_) => None,
        })
    };
    let has_message = messages().any(|message| message.content_type != "session_title");
    let closed = render.append(format, &session_id, &records);
    ParsedBatch {
        parser_state: parser.snapshot_state(),
        last_message_index: messages().next_back().map(|message| message.index),
        has_activity: has_message
            || (format == CliFormat::Agy
                && records
                    .iter()
                    .any(|record| matches!(record, TranscriptRecord::ToolEvent(_)))),
        has_user_input: messages().any(|message| {
            message.role == "user"
                && !matches!(
                    message.content_type.as_str(),
                    "tool_result" | "mcp_tool_result"
                )
        }),
        closed_assistant: closed.iter().any(|message| message.role == "assistant"),
        interrupted: latest_lifecycle_interrupt(Some(format.name()), lines),
        render,
    }
}
