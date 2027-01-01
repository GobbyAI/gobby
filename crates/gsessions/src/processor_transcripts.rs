//! One bounded pass over a registered transcript, and the state a pass advances.
//!
//! A pass reads complete lines, reports what they show and only then commits. A failed
//! report leaves the registration as it was, so the next pass reads the same lines.

use std::fs::Metadata;
use std::io::{self, BufRead, BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime};

use chrono::{DateTime, Utc};
use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::FenceCapture;
use serde_json::Value;
use uuid::Uuid;

use crate::processor::{ProcessorEvent, ProcessorHost, QuotaSignal, check_generation};
use crate::processor_effects::{self, Attachment, Eligibility, Published};
use crate::processor_usage::{
    LiveWrite, SubagentCursors, fresh_records, ingest_subagents, observe_quota, plan_live,
    store_counts, store_runs, store_tail, stored_session, write_live,
};
use crate::reported_usage::collect_runs;
use crate::tail_cursor::latest_lifecycle_interrupt;
use crate::transcript_mirror::{MirrorStart, PassWaits};
use crate::transcript_processing::has_tokens;
use crate::transcripts::index::file_identity;
use crate::transcripts::index_sidecar::{
    ResumePoint, discard_index_sidecar, load_resume_point, persist_index_at,
};
use crate::transcripts::message_stats::{MessageStats, compute_message_stats};
use crate::transcripts::mirror_position::{self, MirrorPosition};
use crate::transcripts::normalize::normalize_transcript_records;
use crate::transcripts::parser::{CliFormat, TranscriptParser};
use crate::transcripts::protocol::TranscriptRecord;
use crate::transcripts::raw_read::{ConfinedPrimary, TranscriptFile, regular_file_metadata};
use crate::transcripts::reader::cli_format;
use crate::transcripts::render::RenderState;
use crate::usage_ledger::ReportedRun;

/// The bytes after which a pass stops, so a long catch-up yields between passes. A
/// single longer line is still read whole.
const CATCHUP_CHUNK_BYTES: u64 = 8 * 1024 * 1024;

/// The file a registration last read: its identity and modification time.
#[derive(Clone, Copy)]
pub(crate) struct FileState {
    identity: (u64, u64),
    modified: Option<SystemTime>,
}

impl FileState {
    pub(crate) fn of(metadata: &Metadata) -> Self {
        Self {
            identity: file_identity(metadata),
            modified: metadata.modified().ok(),
        }
    }

    fn is(self, metadata: &Metadata) -> bool {
        let current = Self::of(metadata);
        self.identity == current.identity && self.modified == current.modified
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
    /// The first pass of a new registration still has to settle where the mirror begins.
    unsettled: bool,
    pub(crate) mirror_start_offset: u64,
    pub(crate) mirror_eligibility: Eligibility,
    pub(crate) attachment: Attachment,
    /// The mirror position last written or loaded.
    saved_position: Option<MirrorPosition>,
    /// The index was held back, because it lies past the mirror position.
    index_owed: bool,
    pub(crate) offset: Option<u64>,
    pub(crate) message_index: Option<usize>,
    parser_state: Option<Value>,
    pub(crate) render: RenderState,
    pub(crate) restored_render: bool,
    pub(crate) completion: Option<Completion>,
    /// The last turn marker read is an interrupt that a later record may still replace,
    /// because the pass that read it stopped before the end of the transcript.
    held_interrupt: bool,
    /// The counts over every record read so far.
    pub(crate) stats: Option<MessageStats>,
    /// The last pass ended at the end of the transcript.
    pub(crate) caught_up: bool,
    pub(crate) subagents: SubagentCursors,
    /// Droid reports a running total. The first one read from the start of a transcript
    /// still holds what the session has stored before.
    droid_total_read: bool,
}

impl Progress {
    /// The progress of a transcript that starts over at `size` bytes.
    fn starting_at(size: u64) -> Self {
        Self {
            mirror_start_offset: size,
            attachment: Attachment {
                history_end: size,
                ..Attachment::default()
            },
            ..Self::default()
        }
    }

    /// The progress of a new registration, resumed from the persisted index when it still
    /// describes the file. Reads the file, so its caller has checked ownership. A file
    /// outside `roots` counts as missing. With a mirror (`mirrored`) the first pass settles
    /// where the mirror begins, so a registration waits for no owner.
    pub(crate) fn open(
        path: &Path,
        roots: &[PathBuf],
        cache_dir: &Path,
        source: &str,
        session_id: Uuid,
        mirrored: bool,
        require_readable: bool,
    ) -> Option<Self> {
        let primary = ConfinedPrimary::new(path.to_path_buf(), roots).ok()?;
        let metadata = if require_readable {
            primary.open().ok()?.metadata().ok()?
        } else {
            regular_file_metadata(path)?
        };
        let mut progress = Self::starting_at(metadata.len());
        progress.file_state = Some(FileState::of(&metadata));
        if mirrored {
            let position = mirror_position::load(path, cache_dir)
                .ok()
                .flatten()
                .filter(|position| position.describes(&metadata));
            progress.unsettled = true;
            progress.saved_position = position;
            progress.attachment.held_since = position.and_then(|position| position.held_since);
        } else {
            let _ = mirror_position::discard(path, cache_dir);
        }
        let format = cli_format(source);
        if let Ok(Some(resume)) =
            load_resume_point(primary.file(), cache_dir, format, &session_id.to_string())
        {
            progress.resume(resume);
        }
        Some(progress)
    }

    /// Sets where the mirror begins, which without an attachment is the transcript's size at
    /// registration. The index stays in use only when nothing before its end is left to mirror;
    /// else reading starts over. Answers whether an attached chat may miss replies.
    fn settle(
        &mut self,
        start: Option<MirrorStart>,
        metadata: &Metadata,
        now: DateTime<Utc>,
    ) -> bool {
        self.unsettled = false;
        self.attachment.known = true;
        self.attachment.start = start;
        let Some(start) = start else {
            return false;
        };
        let (floor, cut) = mirror_position::floor(start, self.saved_position, metadata, now);
        self.mirror_start_offset = floor;
        if self.offset.is_some_and(|offset| offset > floor) {
            self.offset = None;
            self.message_index = None;
            self.parser_state = None;
            self.restored_render = false;
            self.render = RenderState::default();
            self.stats = None;
            self.droid_total_read = false;
        }
        cut
    }

    fn resume(&mut self, resume: ResumePoint) {
        self.offset = Some(resume.offset);
        self.message_index = resume.next_parser_index.checked_sub(1);
        self.parser_state = Some(resume.parser_state);
        self.restored_render = resume.render.is_some();
        self.render = resume.render.unwrap_or_default();
        self.stats = Some(resume.stats);
        self.droid_total_read = true;
    }
}

/// One session's transcript. Its progress is lost with it, so a pass that outlives an
/// unregistration changes nothing that is still visible.
pub(crate) struct Registration {
    pub(crate) session_id: Uuid,
    pub(crate) path: PathBuf,
    pub(crate) source: String,
    /// Held for a whole pass, for a whole turn completion, and while a registration
    /// publishes itself and stores its resumed counts. Every registration of the session
    /// shares it, so one that replaces another waits for the other's work to finish.
    pub(crate) turn: TurnLock,
    progress: Mutex<Progress>,
    /// Outside the progress, which starts over when the transcript is replaced.
    pub(crate) waits: PassWaits,
}

/// The turn lock that every registration of one session shares.
pub(crate) type TurnLock = Arc<tokio::sync::Mutex<()>>;

impl Registration {
    pub(crate) fn new(
        session_id: Uuid,
        path: PathBuf,
        source: String,
        turn: TurnLock,
        progress: Progress,
    ) -> Self {
        Self {
            session_id,
            path,
            source,
            turn,
            progress: Mutex::new(progress),
            waits: PassWaits::default(),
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
    fence: Option<&FenceCapture>,
) -> Result<PassOutcome, DomainError> {
    registration.waits.reset();
    let unsettled = registration.progress().unsettled;
    if unsettled && !settle_start(host, registration, fence).await? {
        return Ok(PassOutcome::IDLE);
    }
    let (file_state, offset) = {
        let progress = registration.progress();
        (progress.file_state, progress.offset.unwrap_or(0))
    };
    let (path, roots) = (registration.path.clone(), host.transcript_roots());
    let read_fence = fence.cloned();
    let opened = blocking(move || {
        check_generation(read_fence.as_ref())?;
        Ok::<_, DomainError>(ConfinedPrimary::new(path, &roots).ok().and_then(|primary| {
            let batch = read_batch(primary.file(), file_state, offset, at_eof).ok()?;
            Some((primary, batch))
        }))
    });
    let Some((primary, batch)) = opened.await?? else {
        return Ok(PassOutcome::IDLE);
    };
    check_generation(fence)?;
    processor_effects::before_read(host, registration).await?;
    let session_id = registration.session_id;
    let format = cli_format(&registration.source);
    let (ledger, now) = (host.ledger(), host.wall_clock());
    if batch.reset
        && let Some(ledger) = &ledger
    {
        // Before the reset itself, so a failed write leaves the reset to the next pass.
        store_counts(ledger.pool, session_id, &MessageStats::default()).await?;
    }
    let (was_caught_up, mirrored, first_total) = {
        let mut progress = registration.progress();
        if batch.reset {
            *progress = Progress::starting_at(batch.metadata.len());
        }
        progress.file_state = Some(FileState::of(&batch.metadata));
        (
            progress.caught_up,
            progress.offset.unwrap_or(0) >= progress.attachment.history_end,
            format == CliFormat::Droid && !progress.droid_total_read,
        )
    };
    if batch.reset {
        let (path, cache) = (registration.path.clone(), cache_dir.to_path_buf());
        // Leftovers no longer match the replaced file, so a failure is harmless.
        let discard_fence = fence.cloned();
        blocking(move || {
            check_generation(discard_fence.as_ref())?;
            let _ = discard_index_sidecar(&path, &cache);
            let _ = mirror_position::discard(&path, &cache);
            Ok::<_, DomainError>(())
        })
        .await??;
    }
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
        registration.progress().caught_up = batch.caught_up;
        let mut primary = primary;
        if let Some(ledger) = &ledger {
            // Droid's settings and the subagent files change without the transcript.
            if format == CliFormat::Droid
                && let Some((row, _)) = stored_session(ledger.pool, session_id, false).await?
            {
                let started_at = row.created_at;
                let (runs, read) = blocking(move || {
                    let runs = collect_runs("droid", "", &[], primary.file(), started_at, now);
                    (runs, primary)
                })
                .await?;
                primary = read;
                store_runs(ledger.pool, session_id, &runs).await?;
            }
            if format == CliFormat::Claude {
                let roots = host.transcript_roots();
                ingest_subagents(ledger.pool, roots, registration, now).await;
            }
        }
        // A waiting reply may have been handed over before this pass read.
        let (metadata, end) = (batch.metadata, batch.end);
        save(host, cache_dir, registration, primary, metadata, end, fence).await?;
        return Ok(PassOutcome::IDLE);
    }

    let _ = host.observe(ProcessorEvent::Revive(session_id)).await;
    let stored = match &ledger {
        Some(ledger) => stored_session(ledger.pool, session_id, first_total).await?,
        None => None,
    };
    let (start, end, caught_up) = (batch.starts[0], batch.end, batch.caught_up);
    let primary = match (&ledger, &stored) {
        (Some(ledger), Some((row, _))) if batch.metadata.len() - start > CATCHUP_CHUNK_BYTES => {
            let (primary, effort_changed) =
                store_tail(ledger, row, registration, primary, format, now).await?;
            if effort_changed {
                let _ = host
                    .observe(ProcessorEvent::SessionUpdated(session_id))
                    .await;
            }
            primary
        }
        _ => primary,
    };
    let parsing = registration.clone();
    let started_at = stored.as_ref().map(|(row, _)| row.created_at);
    let (parsed, metadata, starts, primary) = blocking(move || {
        let text = batch.lines.concat();
        let mut parsed = parse_batch(&parsing, primary.file(), format, &batch.lines, &text);
        if let Some(started_at) = started_at {
            let (name, file) = (format.name(), primary.file());
            parsed.runs = collect_runs(name, &text, &parsed.records, file, started_at, now);
        }
        // A catch-up reads history, whose quota is no longer the current one.
        if was_caught_up && caught_up {
            parsed.quota = fresh_records(&batch, now);
        }
        (parsed, batch.metadata, batch.starts, primary)
    })
    .await?;
    processor_effects::refresh_floor(host, registration).await?;
    if let Some(ledger) = &ledger
        && format == CliFormat::Claude
    {
        let roots = host.transcript_roots();
        ingest_subagents(ledger.pool, roots, registration, now).await;
    }
    let interrupted = parsed.interrupted.unwrap_or(held_interrupt);
    if interrupted && caught_up {
        host.observe(interrupted_turn(end)).await?;
    }
    observe_quota(host, session_id, format.name(), parsed.quota).await;
    let mut stats = registration.progress().stats.clone();
    if parsed.has_activity {
        host.observe(ProcessorEvent::Touch(session_id)).await?;
        let counted = compute_message_stats(format, &parsed.records);
        stats.get_or_insert_default().extend(counted);
    }
    // Nothing after this transaction can fail the pass, so a retry repeats no event.
    if let (Some(ledger), Some((row, totals))) = (&ledger, &stored) {
        let activity = match &stats {
            Some(stats) if parsed.has_activity => {
                let records = &parsed.records;
                let plan = plan_live(row, records, ledger.windows, *totals, caught_up, now).await;
                Some((plan, stats, was_caught_up || mirrored))
            }
            _ => None,
        };
        let write = LiveWrite {
            row,
            runs: &parsed.runs,
            activity,
            records: &parsed.records,
            now,
        };
        let notices = ledger
            .pool
            .transaction(None, async |tx| write_live(tx, write).await)
            .await
            .map_err(DomainError::internal)?;
        if notices.session_updated {
            let _ = host
                .observe(ProcessorEvent::SessionUpdated(session_id))
                .await;
        }
        for frame in notices.frames {
            let _ = host.observe(ProcessorEvent::Usage(frame)).await;
        }
        if notices.activity_line_changed {
            let _ = host
                .observe(ProcessorEvent::ActivityLineChanged(session_id))
                .await;
        }
    }

    let completed_turn = {
        let mut progress = registration.progress();
        progress.offset = Some(end);
        progress.message_index = parsed.last_message_index.or(progress.message_index);
        progress.parser_state = Some(parsed.parser_state);
        progress.render = parsed.render;
        if host.transcript_mirror().is_some() {
            let eligibility = &mut progress.mirror_eligibility;
            processor_effects::locate_records(eligibility, &parsed.records, &starts, start);
        }
        progress.held_interrupt = interrupted && !caught_up;
        progress.stats = stats;
        progress.caught_up = caught_up;
        progress.droid_total_read |= parsed.has_usage;
        let closed_assistant = parsed
            .published
            .closed
            .iter()
            .any(|message| message.role == "assistant");
        let completed_turn = closed_assistant && progress.completion.take().is_some();
        if parsed.has_user_input {
            progress.completion = None;
        }
        completed_turn
    };
    check_generation(fence)?;
    processor_effects::publish(host, registration, parsed.published).await;
    registration.progress().index_owed = true;
    save(host, cache_dir, registration, primary, metadata, end, fence).await?;
    Ok(PassOutcome {
        caught_up,
        completed_turn,
    })
}

/// Settles where the mirror of a new registration begins. The file is looked at after the
/// answer, so an attachment made since the registration lies inside it. False leaves an
/// unreadable transcript to a later pass.
async fn settle_start(
    host: &dyn ProcessorHost,
    registration: &Registration,
    fence: Option<&FenceCapture>,
) -> Result<bool, DomainError> {
    check_generation(fence)?;
    let start = processor_effects::read_start(host, registration).await?;
    let (path, roots) = (registration.path.clone(), host.transcript_roots());
    let read_fence = fence.cloned();
    let metadata = blocking(move || {
        check_generation(read_fence.as_ref())?;
        let primary = ConfinedPrimary::new(path, &roots).ok();
        Ok::<_, DomainError>(
            primary.and_then(|primary| primary.file().open().ok()?.metadata().ok()),
        )
    });
    let Some(metadata) = metadata.await?? else {
        return Ok(false);
    };
    let cut = registration
        .progress()
        .settle(start, &metadata, host.wall_clock());
    if cut {
        let session_id = registration.session_id;
        tracing::warn!(%session_id, "Transcript mirror continues at the end of the transcript");
    }
    Ok(true)
}

/// Saves how far a transcript read up to `end` was mirrored, then its index. The index never
/// lies past the position of an attached session, so a restart reads every reply that is left
/// again; a crash between the two writes only repeats deliveries under the same ids. A failed
/// write is tried again by the next save.
async fn save(
    host: &dyn ProcessorHost,
    cache_dir: &Path,
    registration: &Registration,
    primary: ConfinedPrimary,
    metadata: Metadata,
    end: u64,
    fence: Option<&FenceCapture>,
) -> Result<(), DomainError> {
    let (position, index) = {
        let progress = registration.progress();
        let mut index = progress.index_owed && end == metadata.len();
        let mut position = None;
        if host.transcript_mirror().is_some() {
            if !progress.attachment.known {
                return Ok(());
            }
            let (offset, since) = match progress.attachment.start {
                Some(_) => processor_effects::handed_over_to(&progress, end),
                None => (end, None),
            };
            index &= offset == end;
            let current = MirrorPosition::new(&metadata, offset, since);
            position = (progress.saved_position != Some(current)).then_some(current);
        }
        (position, index)
    };
    if position.is_none() && !index {
        return Ok(());
    }
    let (path, cache) = (registration.path.clone(), cache_dir.to_path_buf());
    let (format, session) = (
        cli_format(&registration.source),
        registration.session_id.to_string(),
    );
    let save_fence = fence.cloned();
    let saved = blocking(move || {
        check_generation(save_fence.as_ref())?;
        if let Some(position) = &position
            && let Err(error) = mirror_position::save(&path, &cache, position)
        {
            return Ok(Err(error));
        }
        if index {
            // Without a current index a restart reads the transcript again.
            let _ = persist_index_at(primary.file(), &cache, format, &session, &metadata);
        }
        Ok::<_, DomainError>(Ok(position))
    })
    .await??;
    match saved {
        Ok(position) => {
            let mut progress = registration.progress();
            progress.saved_position = position.or(progress.saved_position);
            progress.index_owed &= !index;
        }
        Err(error) => {
            let (session_id, kind) = (registration.session_id, error.kind());
            tracing::warn!(%session_id, %kind, "Saving the transcript mirror position failed");
        }
    }
    Ok(())
}

/// Saves after a turn completion closed a group, whose end the transcript does not show. A
/// transcript that changed since the last pass is left to the next one.
pub(crate) async fn save_completion(
    host: &dyn ProcessorHost,
    cache_dir: &Path,
    registration: &Registration,
    fence: Option<&FenceCapture>,
) -> Result<(), DomainError> {
    if host.transcript_mirror().is_none() {
        return Ok(());
    }
    let (file_state, offset) = {
        let progress = registration.progress();
        (progress.file_state, progress.offset.unwrap_or(0))
    };
    let (path, roots) = (registration.path.clone(), host.transcript_roots());
    let opened = blocking(move || {
        let primary = ConfinedPrimary::new(path, &roots).ok()?;
        let metadata = primary.file().open().ok()?.metadata().ok()?;
        let unchanged = file_state.is_some_and(|state| state.is(&metadata));
        (unchanged && metadata.len() >= offset).then_some((primary, metadata))
    });
    match opened.await? {
        Some((primary, metadata)) => {
            save(
                host,
                cache_dir,
                registration,
                primary,
                metadata,
                offset,
                fence,
            )
            .await
        }
        None => Ok(()),
    }
}

/// Runs file and parser work off the event loop.
pub(crate) async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, DomainError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(DomainError::internal)
}

pub(crate) struct Batch {
    /// The file as it was before the first read.
    pub(crate) metadata: Metadata,
    /// The file shrank or was replaced, so reading started over.
    pub(crate) reset: bool,
    pub(crate) lines: Vec<String>,
    /// Where each line starts in the file.
    pub(crate) starts: Vec<u64>,
    pub(crate) end: u64,
    caught_up: bool,
}

pub(crate) fn read_batch(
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
        starts: Vec::new(),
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
        batch.starts.push(batch.end);
        batch.end += length as u64;
        batch
            .lines
            .push(String::from_utf8_lossy(&line).into_owned());
    }
    batch.caught_up |= batch.end >= size;
    Ok(batch)
}

struct ParsedBatch {
    records: Vec<TranscriptRecord>,
    runs: Vec<ReportedRun>,
    quota: Vec<QuotaSignal>,
    has_usage: bool,
    parser_state: Value,
    render: RenderState,
    last_message_index: Option<usize>,
    /// Records that count as session activity; a title alone does not.
    has_activity: bool,
    has_user_input: bool,
    /// The groups this batch closed and the group it leaves open.
    published: Published,
    /// Whether the last turn marker is an interrupt; `None` without a marker.
    interrupted: Option<bool>,
}

fn parse_batch(
    registration: &Registration,
    file: TranscriptFile<'_>,
    format: CliFormat,
    lines: &[String],
    text: &str,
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
    let records = normalize_transcript_records(format, parser.parse_lines(text, start_index));
    let messages = || {
        records.iter().filter_map(|record| match record {
            TranscriptRecord::Message(message) => Some(message),
            TranscriptRecord::ToolEvent(_) | TranscriptRecord::GroupEnd => None,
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
        has_usage: messages().any(|message| message.usage.as_ref().is_some_and(has_tokens)),
        published: Published {
            closed,
            open: render.current().cloned(),
        },
        interrupted: latest_lifecycle_interrupt(Some(format.name()), lines),
        render,
        runs: Vec::new(),
        quota: Vec::new(),
        records,
    }
}
