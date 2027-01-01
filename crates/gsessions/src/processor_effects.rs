//! What a pass publishes once it has committed: the ordered transcript mirror, the
//! attached session's speech feed and the `session_message` broadcast.
//!
//! The order matches `_broadcast_rendered_session_message` and `_mirror_text_blocks`
//! (sessions/processor_stats.py:54-143): each completed assistant group mirrors its
//! eligible text blocks, then its `Speech`, then its `SessionMessage`. A failed effect
//! never fails the pass that came before it, because the pass is already committed and
//! the durable delivery ledger retries a mirror on its own. Failures log Python's five
//! warnings and count `tts_feed_failures_total`, with ids and the failure class only.

use std::collections::HashSet;

use gobby_core::admission::py_strip;
use gobby_core::domain_error::DomainError;
use gobby_core::telemetry::Telemetry;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::kept_replies::KeptReply;
use crate::processor::{ProcessorEvent, ProcessorHost};
use crate::processor_transcripts::Registration;
use crate::transcript_mirror::TranscriptMirror;
use crate::transcripts::protocol::TranscriptRecord;
use crate::transcripts::render::RenderedMessage;

/// The records whose text a completed group may mirror, kept between passes.
#[derive(Default)]
pub(crate) struct Eligibility {
    /// Turns a completion confirmed: each mirrors whole.
    ids: HashSet<String>,
    /// The indexes of assistant records written at or after the mirror floor.
    lines: HashSet<usize>,
}

/// The groups a pass or a turn completion closed, in order, and the group still open.
#[derive(Default)]
pub(crate) struct Published {
    pub(crate) closed: Vec<RenderedMessage>,
    pub(crate) open: Option<RenderedMessage>,
}

/// Runs before a pass reads (sessions/processor_transcripts.py:174-200). Retries the
/// session's held deliveries, then, once after a restore, drops a restored open
/// assistant group whose delivery row already exists. A failed lookup keeps the group.
pub(crate) async fn before_read(host: &dyn ProcessorHost, registration: &Registration) {
    let Some(mirror) = host.transcript_mirror() else {
        return;
    };
    registration.kept.waits.reset();
    let calls = recover_deliveries(mirror, registration);
    registration.kept.waits.scope(calls).await;
}

async fn recover_deliveries(mirror: &dyn TranscriptMirror, registration: &Registration) {
    let session_id = registration.session_id;
    let session = session_id.to_string();
    // First, so the ledger retry below already sends them.
    if let Err(error) = registration.kept.hold(mirror, &session).await {
        let class = error.class();
        tracing::warn!(%session_id, class, "Holding kept transcript replies failed");
    }
    if let Err(error) = mirror.retry_transcript_deliveries(&session).await {
        let class = error.class();
        tracing::warn!(%session_id, class, "Transcript delivery recovery failed");
    }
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
        return;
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
}

/// The mirror floor for this pass: the registration's floor, raised to the attachment's
/// when that is later (sessions/processor_transcripts.py:325-334). `None` without a
/// mirror; `Some(None)` keeps the floor. A failed read fails the pass before it admits
/// anything, as Python's unguarded read does, so no record under an unproved floor is
/// mirrored and the next pass reads the same lines again.
pub(crate) async fn raised_floor(
    host: &dyn ProcessorHost,
    registration: &Registration,
) -> Result<Option<Option<u64>>, DomainError> {
    let Some(mirror) = host.transcript_mirror() else {
        return Ok(None);
    };
    let current = registration.progress().mirror_start_offset;
    let session = registration.session_id.to_string();
    let read = mirror.transcript_mirror_start_offset(&session);
    let attachment = registration
        .kept
        .waits
        .scope(read)
        .await
        .map_err(DomainError::internal)?;
    registration.kept.note_attachment(attachment);
    Ok(Some((attachment > current).then_some(attachment)))
}

/// Commits a pass's floor and the assistant records at or after it. `starts` holds where
/// each line of the batch starts; a record without a line counts at `start`, where the
/// pass began reading (`last_offset`, sessions/processor_transcripts.py:344).
pub(crate) fn admit_records(
    eligibility: &mut Eligibility,
    floor: &mut u64,
    raised: Option<u64>,
    records: &[TranscriptRecord],
    starts: &[u64],
    start: u64,
) {
    if let Some(raised) = raised {
        *floor = raised;
        *eligibility = Eligibility::default();
    }
    for record in records {
        let TranscriptRecord::Message(message) = record else {
            continue;
        };
        let offset = message
            .source_line
            .and_then(|line| starts.get(line).copied())
            .unwrap_or(start);
        if message.role == "assistant" && offset >= *floor {
            eligibility.lines.insert(message.index);
        }
    }
}

/// Marks a turn that a completion confirmed, so it mirrors whole.
pub(crate) fn confirm_turn(eligibility: &mut Eligibility, message: &RenderedMessage) {
    eligibility.ids.insert(message.id.clone());
}

/// Publishes the closed groups, each complete, then the open group, which is not.
pub(crate) async fn publish(
    host: &dyn ProcessorHost,
    registration: &Registration,
    published: Published,
) {
    let session_id = registration.session_id;
    for message in &published.closed {
        if let Some(mirror) = host.transcript_mirror()
            && message.role == "assistant"
        {
            let texts = eligible_texts(registration, message);
            if !texts.is_empty() && !message.id.is_empty() {
                let blocks = mirror_blocks(mirror, registration, &message.id, &texts);
                registration.kept.waits.scope(blocks).await;
            }
        }
        announce(host, session_id, message, true).await;
    }
    if let Some(open) = &published.open {
        announce(host, session_id, open, false).await;
    }
}

/// The text blocks a completed assistant group mirrors. Consumes the group's eligibility.
fn eligible_texts(registration: &Registration, message: &RenderedMessage) -> Vec<String> {
    let mut progress = registration.progress();
    let eligibility = &mut progress.mirror_eligibility;
    let whole_turn = eligibility.ids.remove(&message.id);
    let texts = message
        .content_blocks
        .iter()
        .filter(|block| block.kind == "text")
        .filter_map(|block| {
            let text = block.content.as_str()?;
            let admitted = whole_turn
                || block
                    .source_line
                    .is_some_and(|line| eligibility.lines.contains(&line));
            (admitted && !py_strip(text).is_empty()).then(|| text.to_owned())
        })
        .collect();
    for line in message
        .content_blocks
        .iter()
        .filter_map(|block| block.source_line)
    {
        eligibility.lines.remove(&line);
    }
    texts
}

/// Mirrors each block in order. The last block keeps the turn's id, so its delivery row
/// marks the whole turn. The first failed block and every later one are held, and
/// holding stops at the first block that cannot be held.
async fn mirror_blocks(
    mirror: &dyn TranscriptMirror,
    registration: &Registration,
    turn: &str,
    texts: &[String],
) {
    let session = &registration.session_id.to_string();
    let kept = &registration.kept;
    let last = texts.len() - 1;
    let key = |index: usize| {
        if index == last {
            turn.to_owned()
        } else {
            format!("{turn}#{index}")
        }
    };
    let order = |index: usize| {
        let mut order = Map::new();
        order.insert("transcript_turn_id".into(), json!(turn));
        order.insert("transcript_block_index".into(), json!(index));
        order
    };
    let keep_from = |first: usize| {
        for (index, text) in texts.iter().enumerate().skip(first) {
            kept.keep(KeptReply {
                message_id: key(index),
                order: order(index),
                text: text.clone(),
            });
        }
    };
    // A later reply never overtakes a kept one: the next pass holds both in order.
    if !kept.is_empty() {
        keep_from(0);
        return;
    }
    for (index, text) in texts.iter().enumerate() {
        let (key_at, order_at) = (key(index), order(index));
        let mirrored = mirror.mirror_session_message(session, &key_at, text, Some(&order_at));
        let Err(error) = mirrored.await else {
            continue;
        };
        for (held, text) in texts.iter().enumerate().skip(index) {
            let (key_held, order_held) = (key(held), order(held));
            let hold = mirror.hold_transcript_message(session, &key_held, text, &order_held);
            if let Err(error) = hold.await {
                let class = error.class();
                tracing::warn!(key = %key_held, class, "Holding transcript block failed");
                if error.is_unreached() {
                    keep_from(held);
                }
                break;
            }
        }
        let class = error.class();
        tracing::warn!(message_id = %turn, class, "Transcript mirror failed");
        return;
    }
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
