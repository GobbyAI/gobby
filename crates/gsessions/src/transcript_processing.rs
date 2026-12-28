//! One expired session's transcript, read into its stats and its usage ledger. Ported from
//! Python's `TranscriptProcessingMixin._persist_session_transcript`
//! (sessions/transcript_processing.py).

use std::fs::Metadata;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use chrono::{DateTime, SecondsFormat, TimeDelta, Utc};
use gobby_core::admission::py_strip;
use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::hook_rows::{HookContextUsage, HookUsage};
use crate::model::SessionRow;
use crate::model_context::{WindowRules, reconcile_model, reported_window};
use crate::processing::{Pending, locked_binds};
use crate::processor_transcripts::blocking;
use crate::reported_usage::{api_calls, collect_runs};
use crate::store::session_row;
use crate::token_events::event_timestamp;
use crate::transcripts::index_sidecar::persist_index_at;
use crate::transcripts::message_stats::{MessageStats, compute_message_stats};
use crate::transcripts::normalize::normalize_transcript_records;
use crate::transcripts::parser::{CliFormat, TranscriptParser};
use crate::transcripts::paths::find_supplemental_transcripts;
use crate::transcripts::protocol::{ParsedMessage, TokenUsage, TranscriptRecord};
use crate::transcripts::raw_read::{ConfinedPrimary, TranscriptReferenceError};
use crate::transcripts::reader::cli_format;
use crate::usage_ledger::{
    ReportedRun, TokenEvent, delete_replaced, model_family, record_batch, session_totals,
    upsert_runs, write_context_usage, write_session_usage,
};

/// Older events count in the lifetime totals only.
pub(crate) const RETENTION: TimeDelta = TimeDelta::days(180);

/// The AI family's answer for a model whose transcript and session report no window.
pub trait ModelWindows: Send + Sync {
    fn context_window<'a>(&'a self, provider: &'a str, model: &'a str) -> BoxFut<'a, Option<i32>>;
}

/// What one persist reads and writes through.
pub struct TranscriptPersist<'a> {
    pub pool: &'a Pool,
    /// The only folders a transcript is opened from.
    pub transcript_roots: &'a [PathBuf],
    pub index_cache: &'a Path,
    pub windows: &'a dyn ModelWindows,
    pub now: DateTime<Utc>,
}

/// What a persist leaves for its caller to announce.
#[derive(Debug, Default, PartialEq)]
pub struct PersistedTranscript {
    /// The session's last assistant text changed. Python turns this into an attention
    /// hint, and it is no session event.
    pub activity_line_changed: bool,
    /// One `token_event` frame per inserted parent event, in message order.
    pub token_events: Vec<Value>,
}

/// Replaces the session's transcript events with the whole transcript's and refreshes its
/// totals. A missing or blank transcript writes nothing.
pub async fn persist_session_transcript(
    host: &TranscriptPersist<'_>,
    session_id: Uuid,
    transcript_path: Option<&Path>,
) -> Result<PersistedTranscript, DomainError> {
    persist_transcript(host, session_id, transcript_path, None).await
}

/// The persist of one processing page entry. It reads the transcript only while the row still
/// has the binding the page observed, and each of its writes locks the row and goes ahead only
/// while it still does, so a row that moved keeps what it had and announces no token events.
/// It stores no transcript index, a file write the row's lock could not cover.
pub async fn persist_pending_transcript(
    host: &TranscriptPersist<'_>,
    pending: &Pending,
) -> Result<PersistedTranscript, DomainError> {
    let path = pending.transcript_path.as_deref().map(Path::new);
    persist_transcript(host, pending.id, path, Some(pending)).await
}

/// Whether the row still has `binding`, read under a lock the caller's transaction holds to
/// its end. Without a binding the persist writes unconditionally.
async fn still_bound(
    tx: &Transaction<'_>,
    binding: Option<&Pending>,
) -> Result<bool, TransactionError> {
    match binding {
        Some(pending) => locked_binds(tx, pending).await,
        None => Ok(true),
    }
}

/// Why a bound write did not commit.
enum Unbound {
    /// The row moved after the page; the write rolled back.
    Moved,
    Failed(TransactionError),
}

impl From<TransactionError> for Unbound {
    fn from(error: TransactionError) -> Self {
        Self::Failed(error)
    }
}

async fn persist_transcript(
    host: &TranscriptPersist<'_>,
    session_id: Uuid,
    transcript_path: Option<&Path>,
    binding: Option<&Pending>,
) -> Result<PersistedTranscript, DomainError> {
    let mut persisted = PersistedTranscript::default();
    let Some(path) = transcript_path.filter(|path| !path.as_os_str().is_empty()) else {
        return Ok(persisted);
    };
    let row = host
        .pool
        .transaction(None, async |tx| session_row(tx, session_id).await)
        .await
        .map_err(DomainError::internal)?;
    let Some(row) = row.filter(|row| binding.is_none_or(|pending| pending.binds(row))) else {
        return Ok(persisted);
    };
    let (path, roots, now) = (path.to_path_buf(), host.transcript_roots.to_vec(), host.now);
    let (row, read) = blocking(move || {
        let read = read_transcript(path, &roots, &row, now);
        (row, read)
    })
    .await?;
    let Some(read) = read.map_err(DomainError::internal)? else {
        return Ok(persisted);
    };
    let ReadTranscript {
        primary,
        metadata,
        format,
        records,
        runs,
        subagent_events,
    } = read;

    if !runs.is_empty() {
        // The runs, then the row, as the live write locks them; a moved row rolls them back.
        let upserted = host
            .pool
            .transaction(None, async |tx| -> Result<(), Unbound> {
                upsert_runs(tx, session_id, &runs).await?;
                if still_bound(tx, binding).await? {
                    Ok(())
                } else {
                    Err(Unbound::Moved)
                }
            })
            .await;
        match upserted {
            Ok(()) => {}
            Err(Unbound::Moved) => return Ok(persisted),
            Err(Unbound::Failed(error)) => return Err(DomainError::internal(error)),
        }
    }
    let has_messages = messages(&records).next().is_some();
    if !has_messages && (row.source != "agy" || records.is_empty()) {
        return Ok(persisted);
    }

    let stats = async |tx: &Transaction<'_>| -> Result<Option<bool>, TransactionError> {
        if !still_bound(tx, binding).await? {
            return Ok(None);
        }
        let text = latest_assistant_text(&records).map(AssistantText::Reread);
        let counts = compute_message_stats(format, &records);
        write_stats(tx, session_id, &counts, text).await.map(Some)
    };
    match host.pool.transaction(None, stats).await {
        Ok(Some(changed)) => persisted.activity_line_changed = changed,
        Ok(None) => return Ok(persisted),
        Err(error) => {
            tracing::warn!(%session_id, error_class = error.log_class(), "Transcript stats were not stored")
        }
    }
    // A bound persist stores no index: the file write could not hold the row's lock, and a
    // reader without an index scans the transcript.
    if binding.is_none() {
        let (cache, session) = (host.index_cache.to_path_buf(), session_id.to_string());
        let indexed =
            blocking(move || persist_index_at(primary.file(), &cache, format, &session, &metadata))
                .await?;
        if let Err(error) = indexed {
            tracing::warn!(%session_id, %error, "Transcript index was not stored");
        }
    }
    if !has_messages {
        return Ok(persisted);
    }

    let mut plan = plan_usage(&row, &records, host.windows, now).await;
    plan.events.extend(subagent_events);
    // Token events are announced only from a usage write that held the row bound.
    persisted.token_events = host
        .pool
        .transaction(None, async |tx| -> Result<Vec<Value>, TransactionError> {
            if !still_bound(tx, binding).await? {
                return Ok(Vec::new());
            }
            write_usage(tx, &row, plan, now).await
        })
        .await
        .map_err(DomainError::internal)?;
    Ok(persisted)
}

struct ReadTranscript {
    primary: ConfinedPrimary,
    metadata: Metadata,
    format: CliFormat,
    records: Vec<TranscriptRecord>,
    runs: Vec<ReportedRun>,
    subagent_events: Vec<TokenEvent>,
}

/// None when the transcript is blank, missing or outside its folders.
fn read_transcript(
    path: PathBuf,
    roots: &[PathBuf],
    row: &SessionRow,
    now: DateTime<Utc>,
) -> io::Result<Option<ReadTranscript>> {
    let opened = ConfinedPrimary::new(path, roots)
        .and_then(|primary| primary.open().map(|file| (primary, file)));
    let (primary, mut file) = match opened {
        Ok(opened) => opened,
        Err(TranscriptReferenceError::Unreadable(error)) => return Err(error),
        Err(_) => return Ok(None),
    };
    let metadata = file.metadata()?;
    let mut text = String::new();
    file.read_to_string(&mut text)?;
    if py_strip(&text).is_empty() {
        return Ok(None);
    }
    let format = cli_format(&row.source);
    let file = primary.file();
    let mut parser = TranscriptParser::new(
        format,
        Some(&row.id.to_string()),
        Some(file.path),
        move || now,
    )
    .in_folder(file.folder);
    let records = normalize_transcript_records(format, parser.parse_lines(&text, 0));
    let runs = collect_runs(&row.source, &text, &records, file, row.created_at, now);
    let subagent_events = subagent_events(file.path, roots, row, now);
    Ok(Some(ReadTranscript {
        primary,
        metadata,
        format,
        records,
        runs,
        subagent_events,
    }))
}

/// The usage in the transcripts of the session's subagents. A file that cannot be read, or
/// that leads out of the transcript folders, is skipped.
fn subagent_events(
    transcript: &Path,
    roots: &[PathBuf],
    row: &SessionRow,
    now: DateTime<Utc>,
) -> Vec<TokenEvent> {
    let mut events = Vec::new();
    let mut unread = 0;
    for path in find_supplemental_transcripts("claude", transcript) {
        let mut bytes = Vec::new();
        let read = ConfinedPrimary::new(path.clone(), roots)
            .and_then(|primary| primary.open())
            .is_ok_and(|mut file| file.read_to_end(&mut bytes).is_ok());
        if !read {
            unread += 1;
            continue;
        }
        // A last line without its newline is still being written, unless it is whole.
        let complete = bytes
            .iter()
            .rposition(|byte| *byte == b'\n')
            .map_or(0, |at| at + 1);
        if serde_json::from_slice::<Map<String, Value>>(&bytes[complete..]).is_err() {
            bytes.truncate(complete);
        }
        let stem = path.file_stem().unwrap_or_default().to_string_lossy();
        let agent = stem.strip_prefix("agent-").unwrap_or(&stem);
        let records = TranscriptParser::new(
            CliFormat::Claude,
            Some(&format!("{}:{agent}", row.id)),
            Some(&path),
            move || now,
        )
        .parse_lines(&String::from_utf8_lossy(&bytes), 0);
        events.extend(subagent_usage(row, agent, &records, now));
    }
    if unread > 0 {
        tracing::warn!(session_id = %row.id, unread, "Subagent transcripts were not read");
    }
    events
}

/// The token events of one subagent's records, stored under its parent session.
pub(crate) fn subagent_usage(
    row: &SessionRow,
    agent: &str,
    records: &[TranscriptRecord],
    now: DateTime<Utc>,
) -> impl Iterator<Item = TokenEvent> {
    messages(records).filter_map(move |message| {
        let usage = message.usage.filter(has_tokens)?;
        let metadata = json!({"content_type": message.content_type, "agent_id": agent});
        Some(token_event(
            row,
            "claude",
            message,
            usage,
            message.model.clone(),
            None,
            metadata,
            now,
        ))
    })
}

pub(crate) fn messages(
    records: &[TranscriptRecord],
) -> impl DoubleEndedIterator<Item = &ParsedMessage> {
    records.iter().filter_map(|record| match record {
        TranscriptRecord::Message(message) => Some(message),
        TranscriptRecord::ToolEvent(_) | TranscriptRecord::GroupEnd => None,
    })
}

pub(crate) fn has_tokens(usage: &TokenUsage) -> bool {
    *usage != TokenUsage::default()
}

#[expect(clippy::too_many_arguments, reason = "one argument per column group")]
pub(crate) fn token_event(
    row: &SessionRow,
    source: &str,
    message: &ParsedMessage,
    usage: TokenUsage,
    model: Option<String>,
    context_window: Option<i32>,
    metadata: Value,
    now: DateTime<Utc>,
) -> TokenEvent {
    TokenEvent {
        session_id: row.id,
        project_id: Some(row.project_id),
        message_id: message.message_id.clone().filter(|id| !id.is_empty()),
        source: source.to_owned(),
        origin: "transcript".into(),
        model,
        input_tokens: usage.input_tokens,
        output_tokens: usage.output_tokens,
        cache_creation_tokens: usage.cache_creation_tokens,
        cache_read_tokens: usage.cache_read_tokens,
        context_window,
        event_at: event_timestamp(&message.timestamp, now),
        metadata: Some(metadata),
        api_calls: api_calls(source, message),
    }
}

/// Stores the transcript's counts and last assistant text, and returns whether the text
/// changed. Only a counter that rises is activity. The text was read again, not newly
/// written, so a status line set over it stays.
pub(crate) async fn write_stats(
    tx: &Transaction<'_>,
    session_id: Uuid,
    stats: &MessageStats,
    text: Option<AssistantText<'_>>,
) -> Result<bool, TransactionError> {
    let count = |count: usize| i32::try_from(count).unwrap_or(i32::MAX);
    tx.execute(
        "UPDATE sessions SET message_count = $2, turn_count = $3, tool_call_count = $4,
             updated_at = CURRENT_TIMESTAMP,
             last_activity = CASE WHEN $2 > COALESCE(message_count, 0)
                 OR $3 > COALESCE(turn_count, 0) OR $4 > COALESCE(tool_call_count, 0)
                 THEN CURRENT_TIMESTAMP ELSE last_activity END
         WHERE id = $1",
        &[
            &session_id,
            &count(stats.message_count),
            &count(stats.turn_count),
            &count(stats.tool_call_count),
        ],
    )
    .await?;
    let (statement, text) = match text {
        None => return Ok(false),
        Some(AssistantText::Seed(text)) => (
            "UPDATE sessions SET last_assistant_content = $2
             WHERE id = $1 AND last_assistant_content IS NULL",
            text,
        ),
        Some(AssistantText::Reread(text)) => (
            "UPDATE sessions SET last_assistant_content = $2
             WHERE id = $1 AND last_assistant_content IS DISTINCT FROM $2",
            text,
        ),
        Some(AssistantText::Live(text)) => (
            "UPDATE sessions SET last_assistant_content = $2, status_line = NULL
             WHERE id = $1
                 AND (last_assistant_content IS DISTINCT FROM $2 OR status_line IS NOT NULL)",
            text,
        ),
    };
    Ok(tx.execute(statement, &[&session_id, &text]).await? > 0)
}

/// The session's last assistant text, by how it was found.
pub(crate) enum AssistantText<'a> {
    /// From a saved index: fills an empty column only.
    Seed(&'a str),
    /// Read again from the transcript.
    Reread(&'a str),
    /// New, so it ends the status line that stood in for it.
    Live(&'a str),
}

pub(crate) fn latest_assistant_text(records: &[TranscriptRecord]) -> Option<&str> {
    messages(records)
        .rev()
        .filter(|message| message.role == "assistant" && message.content_type == "text")
        .find_map(|message| Some(py_strip(message.content.as_str()?)).filter(|t| !t.is_empty()))
}

/// How full the context was at one message.
pub(crate) struct Snapshot {
    pub(crate) source: &'static str,
    pub(crate) model: Option<String>,
    pub(crate) window: Option<i32>,
    pub(crate) used: Option<i64>,
    /// The call the occupancy was summed from, when the provider did not report one.
    pub(crate) call: Option<TokenUsage>,
    pub(crate) epoch_reset: bool,
}

enum Step {
    /// The next event, with the snapshot that counts only when the event is inserted.
    Event(Option<Snapshot>),
    Context(Snapshot),
}

/// What the messages say, in their order, before anything is written.
struct UsagePlan {
    /// One per [`Step::Event`], then those of the subagents.
    events: Vec<TokenEvent>,
    steps: Vec<Step>,
    model: Option<String>,
    window: Option<i32>,
}

async fn plan_usage(
    row: &SessionRow,
    records: &[TranscriptRecord],
    windows: &dyn ModelWindows,
    now: DateTime<Utc>,
) -> UsagePlan {
    let source = row.source.as_str();
    let snapshot_source = snapshot_source(source);
    let mut rules = WindowRules::new(windows);
    let mut plan = UsagePlan {
        events: Vec::new(),
        steps: Vec::new(),
        model: row.model.clone().filter(|model| !model.is_empty()),
        window: row.context_window.filter(|window| *window > 0),
    };
    for message in messages(records) {
        let observed = message.model.as_deref().filter(|model| !model.is_empty());
        plan.model = reconcile_model(plan.model.as_deref(), observed);
        let reported = reported_window(&message.raw_json).or(plan.window);
        let window = rules
            .of_message(source, plan.model.as_deref(), reported)
            .await;
        plan.window = window.or(plan.window);
        let shown = observed.or(plan.model.as_deref());
        if source == "grok"
            && let Some(snapshot) =
                Snapshot::reported("grok", shown.map(str::to_owned), window, message)
        {
            plan.steps.push(Step::Context(snapshot));
        }
        let Some(usage) = message.usage.filter(has_tokens) else {
            // These providers can omit a turn's usage and still show its window.
            if let Some(source @ ("droid" | "agy" | "grok")) = snapshot_source
                && let Some(window) = rules.of_snapshot(source, shown, window).await
            {
                plan.steps.push(Step::Context(Snapshot {
                    source,
                    model: shown.map(str::to_owned),
                    window: Some(window),
                    used: None,
                    call: None,
                    epoch_reset: false,
                }));
            }
            continue;
        };
        let snapshot = match snapshot_source {
            None | Some("grok") => None,
            Some(source) if message.context_used_tokens.is_some() => {
                Snapshot::reported(source, plan.model.clone(), window, message)
            }
            Some(source) => {
                let window = rules
                    .of_snapshot(source, plan.model.as_deref(), window)
                    .await;
                Some(Snapshot::of_call(source, plan.model.clone(), window, usage))
            }
        };
        plan.events.push(token_event(
            row,
            source,
            message,
            usage,
            plan.model.clone(),
            window,
            json!({"content_type": message.content_type}),
            now,
        ));
        plan.steps.push(Step::Event(snapshot));
    }
    plan
}

/// Python's `normalize_context_usage_source`.
pub(crate) fn snapshot_source(source: &str) -> Option<&'static str> {
    let source = py_strip(source).to_lowercase().replace('-', "_");
    if source == "claude_code" {
        return Some("claude");
    }
    ["claude", "codex", "droid", "agy", "grok", "web_chat"]
        .into_iter()
        .find(|known| *known == source)
}

/// Replaces the session's events with the plan's, stores its totals and context, and returns
/// the frames of the inserted parent events. A failed write undoes all of it, where Python
/// logs a failed total and keeps the events.
async fn write_usage(
    tx: &Transaction<'_>,
    row: &SessionRow,
    plan: UsagePlan,
    now: DateTime<Utc>,
) -> Result<Vec<Value>, TransactionError> {
    let cutoff = now - RETENTION;
    delete_replaced(tx, row.id, cutoff).await?;
    let mut running = session_totals(tx, row.id).await?;
    let inserted = record_batch(tx, &plan.events, cutoff).await?;

    let mut frames = Vec::new();
    let mut latest: Option<Snapshot> = None;
    let mut events = plan.events.iter().zip(inserted);
    for step in plan.steps {
        match step {
            Step::Context(mut snapshot) => {
                let peak = latest.as_ref().and_then(|latest| latest.used);
                match (snapshot.used, peak) {
                    // A bare window never replaces a known occupancy.
                    (None, Some(_)) => continue,
                    // Grok's occupancy only falls when a compaction starts a new epoch.
                    (Some(used), Some(peak))
                        if snapshot.source == "grok" && !snapshot.epoch_reset =>
                    {
                        snapshot.used = Some(used.max(peak));
                    }
                    _ => {}
                }
                latest = Some(snapshot);
            }
            Step::Event(snapshot) => {
                let Some((event, true)) = events.next() else {
                    continue;
                };
                running.input_tokens += event.input_tokens;
                running.output_tokens += event.output_tokens;
                running.cache_creation_tokens += event.cache_creation_tokens;
                running.cache_read_tokens += event.cache_read_tokens;
                latest = snapshot.or(latest);
                frames.push(frame(event, &running));
            }
        }
    }

    let known = [
        row.usage_input_tokens,
        row.usage_output_tokens,
        row.usage_cache_creation_tokens,
        row.usage_cache_read_tokens,
    ];
    // A transcript without usage leaves totals from another source alone.
    if !plan.events.is_empty() || !known.iter().flatten().any(|tokens| *tokens > 0) {
        let totals = session_totals(tx, row.id).await?;
        let usage = session_usage(&totals, plan.window, plan.model.as_deref());
        write_session_usage(tx, row.id, &usage).await?;
    }
    if let Some(latest) = latest {
        write_context_usage(tx, row.id, &latest.usage(now)).await?;
    }
    Ok(frames)
}

impl Snapshot {
    /// The occupancy that the message itself reports.
    pub(crate) fn reported(
        source: &'static str,
        model: Option<String>,
        window: Option<i32>,
        message: &ParsedMessage,
    ) -> Option<Self> {
        Some(Self {
            source,
            model,
            window,
            used: Some(message.context_used_tokens?.max(0)),
            call: None,
            epoch_reset: message.context_epoch_reset,
        })
    }

    /// The occupancy after one call, summed from the prompt tokens it used.
    pub(crate) fn of_call(
        source: &'static str,
        model: Option<String>,
        window: Option<i32>,
        usage: TokenUsage,
    ) -> Self {
        let prompt = [
            usage.input_tokens,
            usage.cache_read_tokens,
            usage.cache_creation_tokens,
        ];
        let used = prompt
            .into_iter()
            .fold(0, |used: i64, tokens| used.saturating_add(tokens.max(0)));
        Self {
            source,
            model,
            window,
            used: Some(used),
            call: Some(usage),
            epoch_reset: false,
        }
    }

    pub(crate) fn usage(&self, now: DateTime<Utc>) -> HookContextUsage<'_> {
        let column = |tokens: i64| i32::try_from(tokens.max(0)).ok();
        let used = self.used.and_then(column);
        let call = |tokens: fn(&TokenUsage) -> i64| column(tokens(self.call.as_ref()?));
        HookContextUsage {
            source: self.source,
            confidence: if used.is_some() {
                "reported"
            } else {
                "unknown"
            },
            timestamp: now,
            model: self.model.as_deref(),
            context_window: self.window,
            context_used_tokens: used,
            context_usage_ratio: used
                .zip(self.window)
                .map(|(used, window)| (f64::from(used) / f64::from(window)).clamp(0.0, 1.0)),
            raw_prompt_footprint: used,
            uncached_prompt_tokens: call(|usage| usage.input_tokens),
            cache_read_tokens: call(|usage| usage.cache_read_tokens),
            cache_creation_tokens: call(|usage| usage.cache_creation_tokens),
            output_tokens: call(|usage| usage.output_tokens),
        }
    }
}

/// Python's `build_token_event_payload`.
pub(crate) fn frame(event: &TokenEvent, totals: &TokenUsage) -> Value {
    json!({
        "type": "token_event",
        "session_id": event.session_id,
        "project_id": event.project_id,
        "message_id": event.message_id,
        "source": event.source,
        "origin": event.origin,
        "event_at": event.event_at.to_rfc3339_opts(SecondsFormat::Secs, false),
        "model": event.model,
        "model_family": event.model.as_deref().and_then(model_family),
        "input_tokens": event.input_tokens,
        "output_tokens": event.output_tokens,
        "cache_creation_tokens": event.cache_creation_tokens,
        "cache_read_tokens": event.cache_read_tokens,
        "context_window": event.context_window,
        "session_totals": totals,
    })
}

pub(crate) fn session_usage<'a>(
    totals: &TokenUsage,
    context_window: Option<i32>,
    model: Option<&'a str>,
) -> HookUsage<'a> {
    HookUsage {
        input_tokens: totals.input_tokens,
        output_tokens: totals.output_tokens,
        cache_creation_tokens: totals.cache_creation_tokens,
        cache_read_tokens: totals.cache_read_tokens,
        context_window,
        model,
    }
}
