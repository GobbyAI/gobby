//! What a pass publishes once it has committed: the ordered transcript mirror, the
//! attached session's speech feed and the `session_message` broadcast.
//!
//! The order matches `_broadcast_rendered_session_message` and `_mirror_text_blocks`
//! (sessions/processor_stats.py:54-143): each completed assistant group mirrors its
//! eligible text blocks, then its `Speech`, then its `SessionMessage`. A failed effect
//! never fails the pass that came before it, because the pass is already committed. The
//! durable delivery ledger retries a block it holds; a block it could not hold waits here
//! for the next pass. Failures log Python's five warnings and count
//! `tts_feed_failures_total`, with ids and the failure class only.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use gobby_core::admission::py_strip;
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::telemetry::Telemetry;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::processor::{ProcessorEvent, ProcessorHost};
use crate::processor_transcripts::{Progress, Registration};
use crate::transcript_mirror::{MirrorError, MirrorStart, TranscriptMirror};
use crate::transcripts::protocol::TranscriptRecord;
use crate::transcripts::render::RenderedMessage;

/// A completed reply that was not handed over in full. Its texts stay in memory only.
#[derive(Clone)]
struct Reply {
    turn: String,
    /// A completion confirmed the turn, so it mirrors whole.
    whole: bool,
    /// Where its first record at or after the floor starts.
    start: u64,
    /// Every text block, with the place of its record.
    texts: Vec<(u64, String)>,
    /// The first block that was not handed over.
    next: usize,
    since: DateTime<Utc>,
}

impl Reply {
    /// Drops the blocks before the floor. The blocks left count from the first of them, as
    /// for a reader that starts at the floor.
    fn admit(&mut self, floor: u64) {
        if self.whole {
            return;
        }
        let before = self.texts.len();
        self.texts.retain(|(offset, _)| *offset >= floor);
        self.next = self.next.saturating_sub(before - self.texts.len());
        self.start = self.start.max(floor);
    }
}

/// What completed groups may mirror, kept between passes.
#[derive(Default)]
pub(crate) struct Eligibility {
    /// Turns a completion confirmed: each mirrors whole.
    ids: HashSet<String>,
    /// Where each assistant record of an unfinished group starts, by record index.
    lines: HashMap<usize, u64>,
    /// Completed replies not handed over in full, oldest first.
    waiting: Vec<Reply>,
    /// The last try did not reach the mirror's owner with a waiting reply. Until the next try
    /// the replies after it wait too, so the chat gets them in order.
    owner_away: bool,
}

/// What became of a waiting reply.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Handover {
    Done,
    /// The owner answered, so the reply waits for its own sake and later ones may pass it.
    Kept,
    Unreached,
}

/// What is known about the session's attachment to a chat.
#[derive(Default)]
pub(crate) struct Attachment {
    /// The start was read for this file. Before that no position is saved.
    pub(crate) known: bool,
    pub(crate) start: Option<MirrorStart>,
    /// The last read of the start failed.
    pub(crate) failing: bool,
    /// The transcript's size at registration.
    pub(crate) history_end: u64,
    /// Since when the saved position could not move, at registration.
    pub(crate) held_since: Option<DateTime<Utc>>,
}

/// The groups a pass or a turn completion closed, in order, and the group still open.
#[derive(Default)]
pub(crate) struct Published {
    pub(crate) closed: Vec<RenderedMessage>,
    pub(crate) open: Option<RenderedMessage>,
}

/// Runs before a pass reads (sessions/processor_transcripts.py:174-200). Retries the
/// session's held deliveries and waiting replies, then, once after a restore, drops a
/// restored open assistant group whose delivery row already exists. A failed lookup keeps
/// the group. Fails only when replies wait and the attachment's start cannot be read.
pub(crate) async fn before_read(
    host: &dyn ProcessorHost,
    registration: &Registration,
) -> Result<(), DomainError> {
    let Some(mirror) = host.transcript_mirror() else {
        return Ok(());
    };
    let calls = recover_deliveries(host, mirror, registration);
    registration.waits.scope(calls).await
}

async fn recover_deliveries(
    host: &dyn ProcessorHost,
    mirror: &dyn TranscriptMirror,
    registration: &Registration,
) -> Result<(), DomainError> {
    let session_id = registration.session_id;
    let session = session_id.to_string();
    if let Err(error) = mirror.retry_transcript_deliveries(&session).await {
        let class = error.class();
        tracing::warn!(%session_id, class, "Transcript delivery recovery failed");
    }
    retry_waiting(host, mirror, registration).await?;
    let restored = {
        let progress = registration.progress();
        progress.restored_render.then(|| {
            progress
                .render
                .current()
                .filter(|message| message.role == "assistant")
                .map(|message| message.id.clone())
        })
    };
    let Some(restored) = restored else {
        return Ok(());
    };
    let delivered = match restored {
        Some(id) => match mirror.get_transcript_delivery(&session, &id).await {
            Ok(delivered) => delivered,
            Err(error) => {
                let class = error.class();
                tracing::warn!(%session_id, class, "Transcript delivery lookup failed");
                false
            }
        },
        None => false,
    };
    let mut progress = registration.progress();
    if delivered {
        progress.render.discard_current();
    }
    progress.restored_render = false;
    Ok(())
}

/// Asks the mirror where the session's attachment starts. Without an answer the pass fails
/// before it moves anything, and the next pass asks again. Only the first of several failures is
/// logged.
pub(crate) async fn read_start(
    host: &dyn ProcessorHost,
    registration: &Registration,
) -> Result<Option<MirrorStart>, DomainError> {
    let Some(mirror) = host.transcript_mirror() else {
        return Ok(None);
    };
    let session_id = registration.session_id;
    let session = session_id.to_string();
    let read = mirror.transcript_mirror_start_offset(&session);
    let answer = registration.waits.scope(read).await;
    let failed_before = {
        let mut progress = registration.progress();
        std::mem::replace(&mut progress.attachment.failing, answer.is_err())
    };
    answer.map_err(|error| {
        if !failed_before {
            let class = error.class();
            tracing::warn!(%session_id, class, "Transcript mirror start unavailable");
        }
        DomainError::new(
            DomainErrorClass::Unavailable,
            "transcript mirror start unavailable",
        )
    })
}

/// Reads the attachment's start and raises the floor to it when that is later
/// (sessions/processor_transcripts.py:325-334).
pub(crate) async fn refresh_floor(
    host: &dyn ProcessorHost,
    registration: &Registration,
) -> Result<(), DomainError> {
    if host.transcript_mirror().is_none() {
        return Ok(());
    }
    let start = read_start(host, registration).await?;
    let mut progress = registration.progress();
    let state = &mut *progress;
    state.attachment.known = true;
    state.attachment.start = start;
    if let Some(start) = start
        && start.offset > state.mirror_start_offset
    {
        state.mirror_start_offset = start.offset;
        state.mirror_eligibility.ids.clear();
    }
    let floor = state.mirror_start_offset;
    let attached_at = start.map_or(0, |start| start.offset);
    state.mirror_eligibility.waiting.retain_mut(|reply| {
        // What was written before the attachment is not for this chat, confirmed or not.
        reply.whole &= reply.start >= attached_at;
        reply.admit(floor);
        !reply.texts.is_empty()
    });
    // With nothing left to wait behind, a later reply may go out.
    state.mirror_eligibility.owner_away &= !state.mirror_eligibility.waiting.is_empty();
    Ok(())
}

/// Remembers where each assistant record starts. `starts` holds where each line of the batch
/// starts; a record without a line counts at `start`, where the pass began reading
/// (`last_offset`, sessions/processor_transcripts.py:344).
pub(crate) fn locate_records(
    eligibility: &mut Eligibility,
    records: &[TranscriptRecord],
    starts: &[u64],
    start: u64,
) {
    for record in records {
        if let TranscriptRecord::Message(message) = record
            && message.role == "assistant"
        {
            let line = message
                .source_line
                .and_then(|line| starts.get(line).copied());
            eligibility
                .lines
                .insert(message.index, line.unwrap_or(start));
        }
    }
}

/// Marks a turn that a completion confirmed, so it mirrors whole.
pub(crate) fn confirm_turn(eligibility: &mut Eligibility, message: &RenderedMessage) {
    eligibility.ids.insert(message.id.clone());
}

/// The start of the oldest reply not handed over, else `end`, and since when one waits. It is
/// the start of the whole reply, so a reader that begins there builds the same block keys.
pub(crate) fn handed_over_to(progress: &Progress, end: u64) -> (u64, Option<DateTime<Utc>>) {
    let floor = progress.mirror_start_offset;
    let state = &progress.mirror_eligibility;
    let open = progress
        .render
        .current()
        .filter(|message| message.role == "assistant")
        .and_then(|message| first_admitted(state, message, floor));
    let waiting = state.waiting.iter();
    let offset = waiting.clone().map(|reply| reply.start).chain(open).min();
    let since = waiting.map(|reply| reply.since).min();
    (offset.unwrap_or(end).min(end), since)
}

fn first_admitted(state: &Eligibility, message: &RenderedMessage, floor: u64) -> Option<u64> {
    message
        .content_blocks
        .iter()
        .filter_map(|block| state.lines.get(&block.source_line?).copied())
        .filter(|offset| *offset >= floor)
        .min()
}

/// Publishes the closed groups, each complete, then the open group, which is not.
pub(crate) async fn publish(
    host: &dyn ProcessorHost,
    registration: &Registration,
    published: Published,
) {
    let session_id = registration.session_id;
    let mirror = host.transcript_mirror();
    // All of them before the first await: a flush can be dropped at any await, and the pass
    // that read these groups is already committed.
    let mut at = match mirror {
        Some(_) => enqueue(host, registration, &published.closed),
        None => 0,
    };
    for message in &published.closed {
        if let Some(mirror) = mirror {
            let queued = {
                let progress = registration.progress();
                let state = &progress.mirror_eligibility;
                let reply = state.waiting.get(at);
                !state.owner_away && reply.is_some_and(|reply| reply.turn == message.id)
            };
            if queued && hand_over_at(mirror, registration, at, true).await != Handover::Done {
                at += 1;
            }
        }
        announce(host, session_id, message, true).await;
    }
    if let Some(open) = &published.open {
        announce(host, session_id, open, false).await;
    }
}

/// Adds the completed assistant groups that hold text to the waiting replies. Answers the place
/// of the first one.
fn enqueue(
    host: &dyn ProcessorHost,
    registration: &Registration,
    closed: &[RenderedMessage],
) -> usize {
    let now = host.wall_clock();
    let mut progress = registration.progress();
    let first = progress.mirror_eligibility.waiting.len();
    for message in closed.iter().filter(|message| message.role == "assistant") {
        let reply = take_reply(&mut progress, message, now);
        if !message.id.is_empty() && !reply.texts.is_empty() {
            progress.mirror_eligibility.waiting.push(reply);
        }
    }
    first
}

/// Hands over the waiting reply at `at` and removes it once nothing of it is left. The reply
/// stays in the list meanwhile, so a dropped pass loses nothing: a repeated delivery has the
/// same id.
async fn hand_over_at(
    mirror: &dyn TranscriptMirror,
    registration: &Registration,
    at: usize,
    first: bool,
) -> Handover {
    let (mut reply, floor) = {
        let progress = registration.progress();
        let Some(reply) = progress.mirror_eligibility.waiting.get(at) else {
            return Handover::Kept;
        };
        (reply.clone(), progress.mirror_start_offset)
    };
    reply.admit(floor);
    let session = registration.session_id.to_string();
    let calls = hand_over(mirror, &session, &mut reply, first);
    let handover = registration.waits.scope(calls).await;
    let mut progress = registration.progress();
    let state = &mut progress.mirror_eligibility;
    if handover == Handover::Done {
        state.waiting.remove(at);
    } else {
        state.waiting[at] = reply;
    }
    state.owner_away |= handover == Handover::Unreached;
    handover
}

/// Takes a completed assistant group's texts. Consumes the group's eligibility.
fn take_reply(progress: &mut Progress, message: &RenderedMessage, now: DateTime<Utc>) -> Reply {
    let floor = progress.mirror_start_offset;
    let attachment = &progress.attachment;
    let (history_end, held_since) = (attachment.history_end, attachment.held_since);
    let state = &mut progress.mirror_eligibility;
    let whole = state.ids.remove(&message.id);
    let start = first_admitted(state, message, floor).unwrap_or(floor);
    let texts = message
        .content_blocks
        .iter()
        .filter(|block| block.kind == "text")
        .filter_map(|block| {
            let text = block.content.as_str()?;
            // A record without a known place was read before a restart, so before the floor.
            let offset = block
                .source_line
                .and_then(|line| state.lines.get(&line).copied())
                .or(whole.then_some(floor))?;
            (!py_strip(text).is_empty()).then(|| (offset, text.to_owned()))
        })
        .collect();
    for line in message
        .content_blocks
        .iter()
        .filter_map(|block| block.source_line)
    {
        state.lines.remove(&line);
    }
    Reply {
        turn: message.id.clone(),
        whole,
        start,
        texts,
        next: 0,
        // A reply from before the restart may have waited as long as the saved position.
        since: held_since.filter(|_| start < history_end).unwrap_or(now),
    }
}

/// Tries every waiting reply again. One that waited for as long as sent messages are kept is
/// given up: after that, nothing proves that the replies after it were sent. The first one that
/// does not reach the owner ends the try, so the replies after it stay behind it.
async fn retry_waiting(
    host: &dyn ProcessorHost,
    mirror: &dyn TranscriptMirror,
    registration: &Registration,
) -> Result<(), DomainError> {
    let nothing_waits = {
        let mut progress = registration.progress();
        progress.mirror_eligibility.owner_away = false;
        progress.mirror_eligibility.waiting.is_empty()
    };
    if nothing_waits {
        return Ok(());
    }
    refresh_floor(host, registration).await?;
    let (session_id, now) = (registration.session_id, host.wall_clock());
    let left = {
        let mut progress = registration.progress();
        let start = progress.attachment.start;
        let kept_for = start.map(|start| start.kept_for).or(mirror.kept_for());
        let waiting = &mut progress.mirror_eligibility.waiting;
        waiting.retain(|reply| {
            let given_up =
                kept_for.is_some_and(|kept| now.signed_duration_since(reply.since) >= kept);
            if given_up {
                tracing::warn!(%session_id, key = %reply.turn, "Undelivered transcript reply given up");
            }
            !given_up
        });
        waiting.len()
    };
    let mut at = 0;
    for _ in 0..left {
        match hand_over_at(mirror, registration, at, false).await {
            Handover::Done => {}
            Handover::Kept => at += 1,
            Handover::Unreached => break,
        }
    }
    Ok(())
}

/// Hands over what is left of a reply, block by block. The last block keeps the turn's id, so
/// its delivery row marks the whole turn. The first failed block and every later one are held.
/// A refused block is passed, and the reply waits from the first one that cannot be held. Only
/// the `first` try logs failures.
async fn hand_over(
    mirror: &dyn TranscriptMirror,
    session: &str,
    reply: &mut Reply,
    first: bool,
) -> Handover {
    let turn = reply.turn.clone();
    let mut handover = Handover::Done;
    let mut failed = None;
    while let Some((_, text)) = reply.texts.get(reply.next) {
        let index = reply.next;
        let key = if index + 1 == reply.texts.len() {
            turn.clone()
        } else {
            format!("{turn}#{index}")
        };
        let mut order = Map::new();
        order.insert("transcript_turn_id".into(), json!(turn));
        order.insert("transcript_block_index".into(), json!(index));
        if failed.is_none() {
            let mirrored = mirror.mirror_session_message(session, &key, text, Some(&order));
            match mirrored.await {
                Ok(()) => {
                    reply.next += 1;
                    continue;
                }
                Err(error) => failed = Some(error),
            }
        }
        let hold = mirror.hold_transcript_message(session, &key, text, &order);
        if let Err(error) = hold.await {
            let refused = error == MirrorError::Refused;
            if first || refused {
                let class = error.class();
                tracing::warn!(%key, class, "Holding transcript block failed");
            }
            if !refused {
                handover = if error.is_unreached() {
                    Handover::Unreached
                } else {
                    Handover::Kept
                };
                break;
            }
        }
        reply.next += 1;
    }
    if let Some(error) = failed.filter(|_| first) {
        let class = error.class();
        tracing::warn!(message_id = %turn, class, "Transcript mirror failed");
    }
    handover
}

/// The speech feed, whose failure is ignored, then the broadcast.
async fn announce(
    host: &dyn ProcessorHost,
    session_id: Uuid,
    message: &RenderedMessage,
    complete: bool,
) {
    let message = serde_json::to_value(message).unwrap_or(Value::Null);
    let speech = ProcessorEvent::Speech {
        session_id,
        message: message.clone(),
        complete,
    };
    if let Err(error) = host.observe(speech).await {
        Telemetry::global().inc_counter("tts_feed_failures_total", &[], 1);
        let class = error.class().as_str();
        tracing::warn!(%session_id, class, "Attached-session TTS feed failed");
    }
    let _ = host
        .observe(ProcessorEvent::SessionMessage {
            session_id,
            message,
            complete,
        })
        .await;
}
