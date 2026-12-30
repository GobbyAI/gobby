//! What a live pass stores about its session's usage, and the quota records it hands on. Ported
//! from Python's live processor (sessions/processor_usage.py, processor_ledger.py,
//! processor_stats.py, processor_quota.py and subagent_usage.py).

use std::collections::HashMap;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use chrono::{DateTime, SecondsFormat, SubsecRound, TimeDelta, Utc};
use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::hook_rows::HookContextUsage;
use crate::model::SessionRow;
use crate::model_context::{WindowRules, reconcile_model, reported_window};
use crate::processor::{LiveLedger, ProcessorHost, QuotaSignal};
use crate::processor_transcripts::{Batch, FileState, Registration, blocking, read_batch};
use crate::store::session_row;
use crate::token_events::zoned_timestamp;
use crate::transcript_processing::{
    AssistantText, ModelWindows, RETENTION, Snapshot, frame, has_tokens, latest_assistant_text,
    messages, session_usage, snapshot_source, subagent_usage, token_event, write_stats,
};
use crate::transcripts::message_stats::MessageStats;
use crate::transcripts::parser::{CliFormat, TranscriptParser, observed_reasoning_effort};
use crate::transcripts::paths::find_supplemental_transcripts;
use crate::transcripts::protocol::{ParsedMessage, TokenUsage, TranscriptRecord};
use crate::transcripts::raw_read::ConfinedPrimary;
use crate::usage_ledger::{
    ReportedRun, TokenEvent, record_batch, session_totals, upsert_runs, write_context_usage,
    write_session_usage,
};

/// The first window read from the end of a transcript whose catch-up takes several passes.
const TAIL_BYTES: u64 = 512 * 1024;
/// How far from now, either way, a record still shows the current quota.
const QUOTA_FRESHNESS: TimeDelta = TimeDelta::minutes(15);
/// Usage summed over every call of a turn, which says nothing about the current context.
const TURN_BOUNDARY: &str = "turn_completed";

/// The session's row. With `first_total`, also its stored token totals, otherwise zeros.
pub(crate) async fn stored_session(
    pool: &Pool,
    session_id: Uuid,
    first_total: bool,
) -> Result<Option<(SessionRow, TokenUsage)>, DomainError> {
    pool.transaction(None, async |tx| {
        let Some(row) = session_row(tx, session_id).await? else {
            return Ok::<_, TransactionError>(None);
        };
        let totals = if first_total {
            session_totals(tx, session_id).await?
        } else {
            TokenUsage::default()
        };
        Ok(Some((row, totals)))
    })
    .await
    .map_err(DomainError::internal)
}

/// Stores counts that come from no new text: those of a resumed or a replaced transcript.
/// Returns whether the stored text changed.
pub(crate) async fn store_counts(
    pool: &Pool,
    session_id: Uuid,
    stats: &MessageStats,
) -> Result<bool, DomainError> {
    let text = stats
        .last_assistant_content
        .as_deref()
        .map(AssistantText::Seed);
    pool.transaction(None, async |tx| {
        write_stats(tx, session_id, stats, text).await
    })
    .await
    .map_err(DomainError::internal)
}

pub(crate) async fn store_runs(
    pool: &Pool,
    session_id: Uuid,
    runs: &[ReportedRun],
) -> Result<(), DomainError> {
    if runs.is_empty() {
        return Ok(());
    }
    pool.transaction(None, async |tx| upsert_runs(tx, session_id, runs).await)
        .await
        .map_err(DomainError::internal)
}

/// How far each subagent file was read, by path.
pub(crate) type SubagentCursors = HashMap<PathBuf, SubagentCursor>;

#[derive(Clone)]
pub(crate) struct SubagentCursor {
    file_state: FileState,
    offset: u64,
    next_index: usize,
    parser_state: Value,
}

struct SubagentRead {
    /// Each agent whose new records carry usage.
    usage: Vec<(String, Vec<TranscriptRecord>)>,
    cursors: SubagentCursors,
    /// A file could not be read. It keeps its cursor.
    failed: bool,
}

/// Stores the new usage of the session's subagents. A failure is logged and leaves the
/// cursors for the next pass, so the parent's own pass goes on.
pub(crate) async fn ingest_subagents(
    pool: &Pool,
    roots: Vec<PathBuf>,
    registration: &Registration,
    now: DateTime<Utc>,
) {
    let session_id = registration.session_id;
    let warn = |failure: &str| {
        tracing::warn!(%session_id, failure, "Subagent usage was not stored; the next pass retries");
    };
    let (path, cursors) = (
        registration.path.clone(),
        registration.progress().subagents.clone(),
    );
    let read = blocking(move || read_subagents(&path, &roots, session_id, cursors)).await;
    let Ok(read) = read else {
        return warn("read");
    };
    if read.failed {
        warn("read");
    }
    if !read.usage.is_empty() {
        let usage = &read.usage;
        let stored = pool
            .transaction(None, async |tx| {
                store_subagents(tx, session_id, usage, now).await
            })
            .await;
        match stored {
            Ok(true) => {}
            Ok(false) => return,
            Err(_) => return warn("insert"),
        }
    }
    registration.progress().subagents = read.cursors;
}

fn read_subagents(
    transcript: &Path,
    roots: &[PathBuf],
    session_id: Uuid,
    mut prior: SubagentCursors,
) -> SubagentRead {
    let mut read = SubagentRead {
        usage: Vec::new(),
        cursors: SubagentCursors::new(),
        failed: false,
    };
    for path in find_supplemental_transcripts("claude", transcript) {
        let cursor = prior.remove(&path);
        let (file_state, offset) = cursor
            .as_ref()
            .map_or((None, 0), |cursor| (Some(cursor.file_state), cursor.offset));
        // Open the confined target, while keeping the alias as the child identity.
        let batch = path
            .canonicalize()
            .ok()
            .and_then(|target| ConfinedPrimary::new(target, roots).ok())
            .and_then(|primary| read_batch(primary.file(), file_state, offset, true).ok());
        let Some(batch) = batch else {
            read.failed = true;
            read.cursors.extend(cursor.map(|cursor| (path, cursor)));
            continue;
        };
        let cursor = cursor.filter(|_| !batch.reset);
        let first_index = cursor.as_ref().map_or(0, |cursor| cursor.next_index);
        let stem = path.file_stem().unwrap_or_default().to_string_lossy();
        let agent = stem.strip_prefix("agent-").unwrap_or(&stem).to_owned();
        let name = format!("{session_id}:{agent}");
        let mut parser =
            TranscriptParser::new(CliFormat::Claude, Some(&name), Some(&path), Utc::now);
        if let Some(cursor) = &cursor {
            parser.hydrate_state(&cursor.parser_state);
        }
        let records = parser.parse_lines(&batch.lines.concat(), first_index);
        let next_index = messages(&records)
            .next_back()
            .map_or(first_index, |message| message.index + 1);
        let cursor = SubagentCursor {
            file_state: FileState::of(&batch.metadata),
            offset: batch.end,
            next_index,
            parser_state: parser.snapshot_state(),
        };
        read.cursors.insert(path, cursor);
        if messages(&records).any(|message| message.usage.as_ref().is_some_and(has_tokens)) {
            read.usage.push((agent, records));
        }
    }
    read
}

/// False when the session has no row.
async fn store_subagents(
    tx: &Transaction<'_>,
    session_id: Uuid,
    usage: &[(String, Vec<TranscriptRecord>)],
    now: DateTime<Utc>,
) -> Result<bool, TransactionError> {
    let Some(row) = session_row(tx, session_id).await? else {
        return Ok(false);
    };
    let events: Vec<_> = usage
        .iter()
        .flat_map(|(agent, records)| subagent_usage(&row, agent, records, now))
        .collect();
    record_batch(tx, &events, now - RETENTION).await?;
    let totals = session_totals(tx, session_id).await?;
    // The window and the model belong to the parent's own messages.
    write_session_usage(tx, session_id, &session_usage(&totals, None, None)).await?;
    Ok(true)
}

/// Stores the occupancy and effort at the end of a transcript whose catch-up has several
/// passes left, so readers see the live context size meanwhile. Also returns whether the
/// stored effort changed.
pub(crate) async fn store_tail(
    ledger: &LiveLedger<'_>,
    row: &SessionRow,
    registration: &Registration,
    mut primary: ConfinedPrimary,
    format: CliFormat,
    now: DateTime<Utc>,
) -> Result<(ConfinedPrimary, bool), DomainError> {
    let Some(source) = snapshot_source(&registration.source) else {
        return Ok((primary, false));
    };
    // Their lines carry no occupancy.
    if matches!(format, CliFormat::Droid | CliFormat::Agy) {
        return Ok((primary, false));
    }
    let mut limit = TAIL_BYTES;
    loop {
        let session = row.id.to_string();
        let (read, held) = blocking(move || {
            let read = read_tail(&primary, format, &session, limit);
            (read, primary)
        })
        .await?;
        primary = held;
        let Ok((records, whole)) = read else {
            return Ok((primary, false));
        };
        let snapshot = tail_snapshot(row, source, &records, ledger.windows).await;
        // One long line can fill any window, so a window without a reading grows.
        if snapshot.is_none() && !whole {
            limit *= 4;
            continue;
        }
        let effort = observed_effort(messages(&records));
        let changed = ledger
            .pool
            .transaction(None, async |tx| {
                let changed = write_effort(tx, row.id, effort.as_deref()).await?;
                if let Some(snapshot) = &snapshot {
                    write_context_usage(tx, row.id, &snapshot.usage(now)).await?;
                }
                Ok::<_, TransactionError>(changed)
            })
            .await
            .map_err(DomainError::internal)?;
        return Ok((primary, changed));
    }
}

/// The records of the complete lines in the last `limit` bytes, and whether that is the
/// whole file.
fn read_tail(
    primary: &ConfinedPrimary,
    format: CliFormat,
    session: &str,
    limit: u64,
) -> io::Result<(Vec<TranscriptRecord>, bool)> {
    let file = primary.file();
    let mut reader = file.open()?;
    let start = reader.metadata()?.len().saturating_sub(limit);
    reader.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    reader.read_to_end(&mut bytes)?;
    let newline = |byte: &u8| *byte == b'\n';
    let end = bytes.iter().rposition(newline).map_or(0, |at| at + 1);
    let first = match start {
        0 => 0,
        _ => bytes.iter().position(newline).map_or(end, |at| at + 1),
    };
    let text = String::from_utf8_lossy(&bytes[first..end]);
    let records = TranscriptParser::new(format, Some(session), Some(file.path), Utc::now)
        .in_folder(file.folder)
        .parse_lines(&text, 0);
    Ok((records, start == 0))
}

async fn tail_snapshot(
    row: &SessionRow,
    source: &'static str,
    records: &[TranscriptRecord],
    windows: &dyn ModelWindows,
) -> Option<Snapshot> {
    let (message, usage) = messages(records).rev().find_map(|message| {
        let usage = message
            .usage
            .filter(|usage| has_tokens(usage) && message.content_type != TURN_BOUNDARY);
        (message.context_used_tokens.is_some() || usage.is_some()).then_some((message, usage))
    })?;
    let window =
        reported_window(&message.raw_json).or(row.context_window.filter(|window| *window > 0));
    let model = reconcile_model(row.model.as_deref(), message.model.as_deref());
    if let Some(snapshot) = Snapshot::reported(source, model.clone(), window, message) {
        return Some(snapshot);
    }
    let window = WindowRules::new(windows)
        .of_snapshot(source, model.as_deref(), window)
        .await;
    Some(Snapshot::of_call(source, model, window, usage?))
}

fn observed_effort<'a>(
    messages: impl DoubleEndedIterator<Item = &'a ParsedMessage>,
) -> Option<String> {
    messages.rev().find_map(|message| {
        let stated = message.reasoning_effort.clone();
        stated
            .filter(|effort| !effort.is_empty())
            .or_else(|| observed_reasoning_effort(&message.raw_json))
    })
}

/// Returns whether the stored effort changed.
async fn write_effort(
    tx: &Transaction<'_>,
    session_id: Uuid,
    effort: Option<&str>,
) -> Result<bool, TransactionError> {
    if effort.is_none() {
        return Ok(false);
    }
    let changed = tx
        .execute(
            "UPDATE sessions SET reasoning_effort = $2, updated_at = CURRENT_TIMESTAMP
             WHERE id = $1 AND reasoning_effort IS DISTINCT FROM $2",
            &[&session_id, &effort],
        )
        .await?;
    Ok(changed > 0)
}

/// What the messages of one pass say about the session.
pub(crate) struct LivePlan {
    effort: Option<String>,
    model: Option<String>,
    /// None when no message shows usage, occupancy or a window.
    usage: Option<LiveUsage>,
}

struct LiveUsage {
    window: Option<i32>,
    events: Vec<TokenEvent>,
    snapshot: Option<Snapshot>,
}

/// `counted` is the part of a first Droid total that the session has already stored. A pass
/// that stops before the end of the transcript shows history, so it plans no occupancy or
/// effort.
pub(crate) async fn plan_live(
    row: &SessionRow,
    records: &[TranscriptRecord],
    windows: &dyn ModelWindows,
    counted: TokenUsage,
    caught_up: bool,
    now: DateTime<Utc>,
) -> LivePlan {
    let messages: Vec<_> = messages(records)
        .filter(|message| message.content_type != "session_title")
        .map(|message| {
            let usage = message.usage.map(|usage| beyond(usage, counted));
            (message, usage.filter(has_tokens))
        })
        .collect();
    let mut plan = LivePlan {
        effort: caught_up
            .then(|| observed_effort(messages.iter().map(|(message, _)| *message)))
            .flatten(),
        model: row.model.clone().filter(|model| !model.is_empty()),
        usage: None,
    };
    let observed = |message: &ParsedMessage| message.model.clone().filter(|m| !m.is_empty());
    if !messages.iter().any(|(message, usage)| {
        usage.is_some()
            || message.context_used_tokens.is_some()
            || reported_window(&message.raw_json).is_some()
    }) {
        for (message, _) in &messages {
            plan.model = reconcile_model(plan.model.as_deref(), observed(message).as_deref());
        }
        return plan;
    }

    let source = row.source.as_str();
    let named_source = snapshot_source(source);
    let mut rules = WindowRules::new(windows);
    let mut live = LiveUsage {
        window: row.context_window.filter(|window| *window > 0),
        events: Vec::new(),
        snapshot: None,
    };
    // A known occupancy stands until a newer reading replaces it.
    let mut known = row.context_usage_confidence.as_deref() == Some("reported");
    // The session's stored occupancy, until Grok compacts.
    let mut epoch_stored = row.context_used_tokens.map(i64::from);
    for (message, usage) in messages {
        plan.model = reconcile_model(plan.model.as_deref(), observed(message).as_deref());
        let reported = reported_window(&message.raw_json).or(live.window);
        let window = rules
            .of_message(source, plan.model.as_deref(), reported)
            .await;
        live.window = window.or(live.window);
        if let Some(named) = named_source
            && let Some(mut snapshot) =
                Snapshot::reported(named, plan.model.clone(), window, message)
        {
            if source == "grok" {
                // Its reading is the highest one since the last compaction.
                if message.context_epoch_reset {
                    epoch_stored = snapshot.used;
                } else {
                    let current = live.snapshot.as_ref().and_then(|current| current.used);
                    let stored = epoch_stored.filter(|_| known);
                    snapshot.used = snapshot.used.max(current).max(stored);
                }
            }
            live.snapshot = Some(snapshot);
            known = true;
        }
        let Some(usage) = usage else {
            if !known && let Some(named @ ("droid" | "agy" | "grok")) = named_source {
                let window = rules
                    .of_snapshot(named, plan.model.as_deref(), window)
                    .await;
                live.snapshot = window.map(|window| Snapshot {
                    source: named,
                    model: plan.model.clone(),
                    window: Some(window),
                    used: None,
                    call: None,
                    epoch_reset: false,
                });
            }
            continue;
        };
        live.events.push(token_event(
            row,
            source,
            message,
            usage,
            plan.model.clone(),
            window,
            json!({"content_type": message.content_type}),
            now,
        ));
        // Droid's usage spans every call since the last read.
        if message.content_type != TURN_BOUNDARY
            && message.context_used_tokens.is_none()
            && source != "droid"
            && !(source == "grok" && known)
        {
            live.snapshot = match named_source {
                Some(named) => {
                    let window = rules
                        .of_snapshot(named, plan.model.as_deref(), window)
                        .await;
                    Some(Snapshot::of_call(named, plan.model.clone(), window, usage))
                }
                None => None,
            };
            known = true;
        }
    }
    live.snapshot = live.snapshot.filter(|_| caught_up);
    plan.usage = Some(live);
    plan
}

fn beyond(usage: TokenUsage, counted: TokenUsage) -> TokenUsage {
    let beyond = |total: i64, counted| total.saturating_sub(counted).max(0);
    if counted == TokenUsage::default() {
        return usage;
    }
    TokenUsage {
        input_tokens: beyond(usage.input_tokens, counted.input_tokens),
        output_tokens: beyond(usage.output_tokens, counted.output_tokens),
        cache_creation_tokens: beyond(usage.cache_creation_tokens, counted.cache_creation_tokens),
        cache_read_tokens: beyond(usage.cache_read_tokens, counted.cache_read_tokens),
    }
}

/// Everything one pass stores about its own session.
pub(crate) struct LiveWrite<'a> {
    pub(crate) row: &'a SessionRow,
    pub(crate) runs: &'a [ReportedRun],
    /// The plan, the running counts and whether the text is live, when the pass has activity.
    pub(crate) activity: Option<(LivePlan, &'a MessageStats, bool)>,
    pub(crate) records: &'a [TranscriptRecord],
    pub(crate) now: DateTime<Utc>,
}

/// What a pass announces once its transaction is committed, in the order sent.
#[derive(Default)]
pub(crate) struct LiveNotices {
    /// The stored effort or model changed.
    pub(crate) session_updated: bool,
    pub(crate) frames: Vec<Value>,
    /// The stored text changed or its status line was cleared.
    pub(crate) activity_line_changed: bool,
}

pub(crate) async fn write_live(
    tx: &Transaction<'_>,
    write: LiveWrite<'_>,
) -> Result<LiveNotices, TransactionError> {
    let (row, now) = (write.row, write.now);
    if !write.runs.is_empty() {
        upsert_runs(tx, row.id, write.runs).await?;
    }
    let Some((plan, stats, live_text)) = write.activity else {
        return Ok(LiveNotices::default());
    };
    let effort_changed = write_effort(tx, row.id, plan.effort.as_deref()).await?;
    let (frames, model_changed) = match plan.usage {
        Some(usage) => {
            let frames = write_usage(tx, row, plan.model.as_deref(), usage, now).await?;
            (frames, false)
        }
        None if plan.model.is_some() && plan.model != row.model => {
            let changed = tx
                .execute(
                    "UPDATE sessions SET model = $2, updated_at = CURRENT_TIMESTAMP
                     WHERE id = $1 AND model IS DISTINCT FROM $2",
                    &[&row.id, &plan.model],
                )
                .await?;
            (Vec::new(), changed > 0)
        }
        None => (Vec::new(), false),
    };
    let text = latest_assistant_text(write.records).map(if live_text {
        AssistantText::Live
    } else {
        AssistantText::Reread
    });
    let activity_line_changed = write_stats(tx, row.id, stats, text).await?;
    Ok(LiveNotices {
        session_updated: effort_changed || model_changed,
        frames,
        activity_line_changed,
    })
}

async fn write_usage(
    tx: &Transaction<'_>,
    row: &SessionRow,
    model: Option<&str>,
    usage: LiveUsage,
    now: DateTime<Utc>,
) -> Result<Vec<Value>, TransactionError> {
    let inserted = record_batch(tx, &usage.events, now - RETENTION).await?;
    let totals = session_totals(tx, row.id).await?;
    let stored: Vec<_> = usage
        .events
        .iter()
        .zip(inserted)
        .filter_map(|(event, inserted)| inserted.then_some(event))
        .collect();
    // Each frame carries the totals up to its own event.
    let mut running = stored.iter().fold(totals, |before, event| TokenUsage {
        input_tokens: before.input_tokens - event.input_tokens,
        output_tokens: before.output_tokens - event.output_tokens,
        cache_creation_tokens: before.cache_creation_tokens - event.cache_creation_tokens,
        cache_read_tokens: before.cache_read_tokens - event.cache_read_tokens,
    });
    let mut frames = Vec::new();
    for event in &stored {
        running.input_tokens += event.input_tokens;
        running.output_tokens += event.output_tokens;
        running.cache_creation_tokens += event.cache_creation_tokens;
        running.cache_read_tokens += event.cache_read_tokens;
        frames.push(frame(event, &running));
    }
    // A replay repairs the totals too.
    if !usage.events.is_empty() {
        let stored = session_usage(&totals, usage.window, model);
        write_session_usage(tx, row.id, &stored).await?;
    }
    let occupancy = usage.snapshot.as_ref().map(|snapshot| snapshot.usage(now));
    if let Some(occupancy) = &occupancy {
        write_context_usage(tx, row.id, occupancy).await?;
    }
    if stored.is_empty() && occupancy.is_none() {
        return Ok(frames);
    }
    let window = match &occupancy {
        Some(occupancy) if stored.is_empty() => occupancy.context_window,
        _ => usage.window,
    };
    let updated_at = usage.events.last().map_or(now, |event| event.event_at);
    frames.push(usage_frame(
        row,
        model,
        window,
        &totals,
        updated_at,
        occupancy.as_ref(),
    ));
    Ok(frames)
}

/// Without a new occupancy its keys are absent, so clients keep the last one.
fn usage_frame(
    row: &SessionRow,
    model: Option<&str>,
    window: Option<i32>,
    totals: &TokenUsage,
    updated_at: DateTime<Utc>,
    occupancy: Option<&HookContextUsage<'_>>,
) -> Value {
    let mut frame = json!({
        "type": "session_usage_updated",
        "session_id": row.id,
        "project_id": row.project_id,
        "model": model,
        "context_window": window,
        "usage_input_tokens": totals.input_tokens,
        "usage_output_tokens": totals.output_tokens,
        "usage_cache_creation_tokens": totals.cache_creation_tokens,
        "usage_cache_read_tokens": totals.cache_read_tokens,
        "updated_at": updated_at.trunc_subsecs(0).to_rfc3339_opts(SecondsFormat::Secs, false),
    });
    if let Some(occupancy) = occupancy {
        frame["context_used_tokens"] = json!(occupancy.context_used_tokens);
        frame["context_usage_ratio"] = json!(occupancy.context_usage_ratio);
        frame["context_usage_source"] = json!(occupancy.source);
        frame["context_usage_confidence"] = json!(occupancy.confidence);
        frame["last_prompt_input_tokens"] = json!(occupancy.raw_prompt_footprint);
        frame["last_prompt_uncached_input_tokens"] = json!(occupancy.uncached_prompt_tokens);
        frame["last_prompt_cache_read_tokens"] = json!(occupancy.cache_read_tokens);
        frame["last_prompt_cache_creation_tokens"] = json!(occupancy.cache_creation_tokens);
        frame["last_completion_output_tokens"] = json!(occupancy.output_tokens);
    }
    frame
}

/// The batch's records with a time of their own near `now`.
pub(crate) fn fresh_records(batch: &Batch, now: DateTime<Utc>) -> Vec<QuotaSignal> {
    let lines = batch.lines.iter().zip(&batch.starts);
    lines
        .filter_map(|(line, &cursor)| {
            let record: Map<String, Value> = serde_json::from_str(line).ok()?;
            let observed_at = zoned_timestamp(record.get("timestamp")?.as_str()?)?;
            ((now - observed_at).abs() <= QUOTA_FRESHNESS).then_some(QuotaSignal {
                record,
                observed_at,
                cursor,
            })
        })
        .collect()
}

/// Hands the pass's quota readings on. A failure changes nothing else in the pass.
pub(crate) async fn observe_quota(
    host: &dyn ProcessorHost,
    session_id: Uuid,
    provider: &str,
    mut signals: Vec<QuotaSignal>,
) {
    signals.retain(|signal| host.reads_quota(provider, signal));
    if signals.is_empty() {
        return;
    }
    if let Ok(generation) = host.turn_generation(session_id).await {
        let source_key = format!("{session_id}:{generation}");
        let _ = host.observe_quota(provider, source_key, signals).await;
    }
}
