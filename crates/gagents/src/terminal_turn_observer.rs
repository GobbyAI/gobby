//! Dormant observer for a turn interrupted through the terminal write seam.

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use chrono::Utc;
use gobby_core::family::websocket::WsFrame;
use gobby_core::json::Json;
use gobby_core::route_family::BoxFut;
use gobby_terminals::turn_observer::{OperatorWriteOutcome, TerminalTurnObserver};
use serde_json::Value;
use tokio::sync::mpsc;
use tokio::time::Instant;
use uuid::Uuid;

use crate::turn::{Cursor, TurnDisposition, TurnEvidence, TurnReducer, TurnSnapshot};

// Bound queued relay work and retain the same confirmation window and tail as Python.
const INGRESS_CAPACITY: usize = 64;
const CANDIDATE_TTL: Duration = Duration::from_secs(5);
const OUTPUT_TAIL_CHARS: usize = 4096;

/// Facts from the terminal registry and its bound session.
pub struct ObservedTerminalSession {
    pub session_id: Uuid,
    pub source: String,
    pub active: bool,
}

pub type TerminalSessionLookup =
    Arc<dyn Fn(Uuid) -> BoxFut<'static, Option<ObservedTerminalSession>> + Send + Sync>;

/// The nonblocking end of the ordered terminal observation queue.
pub struct MediatedInterruptObserver {
    ingress: mpsc::Sender<Observation>,
    epoch: Arc<AtomicU64>,
}

impl MediatedInterruptObserver {
    fn submit(&self, terminal_id: Uuid, event: Event) {
        let observation = Observation {
            terminal_id,
            epoch: self.epoch.load(Ordering::SeqCst),
            at: Instant::now(),
            event,
        };
        if matches!(
            self.ingress.try_send(observation),
            Err(mpsc::error::TrySendError::Full(_))
        ) {
            // An intervening write may have been lost. Require a new candidate.
            self.epoch.fetch_add(1, Ordering::SeqCst);
        }
    }
}

impl TerminalTurnObserver for MediatedInterruptObserver {
    fn admitted_write(
        &self,
        terminal_id: Uuid,
        attachment_id: Uuid,
        client_write_seq: u64,
        payload: &str,
        outcome: &OperatorWriteOutcome,
    ) {
        if !matches!(outcome, OperatorWriteOutcome::Refused { .. }) {
            let event = match payload {
                "\u{3}" | "\u{1b}" => Event::Interrupt {
                    attachment_id,
                    seq: client_write_seq,
                },
                _ => Event::InterveningInput,
            };
            self.submit(terminal_id, event);
        }
    }

    fn output_frame(&self, terminal_id: Uuid, attachment_id: Uuid, frame: &WsFrame) {
        let event = match frame {
            WsFrame::Text(frame) => serde_json::from_str::<Value>(frame).ok(),
            _ => None,
        };
        let output = event
            .as_ref()
            .filter(|event| event["type"] == "terminal_output")
            .and_then(|event| event["data"].as_str());
        if output != Some("") {
            // Fragment wrappers and unreadable frames interrupt the ANSI stream.
            self.submit(
                terminal_id,
                Event::Output {
                    attachment_id,
                    text: output.map(|output| output[tail_start(output)..].to_owned()),
                },
            );
        }
    }

    fn output_gap(&self, terminal_id: Uuid, attachment_id: Uuid) {
        self.submit(
            terminal_id,
            Event::Output {
                attachment_id,
                text: None,
            },
        );
    }
}

enum Event {
    Interrupt {
        attachment_id: Uuid,
        seq: u64,
    },
    InterveningInput,
    Output {
        attachment_id: Uuid,
        text: Option<String>,
    },
}

struct Observation {
    terminal_id: Uuid,
    epoch: u64,
    at: Instant,
    event: Event,
}

struct Candidate {
    attachment_id: Uuid,
    session_id: Uuid,
    turn: TurnSnapshot,
    seq: u64,
    expires_at: Instant,
    output: String,
}

/// Create the callback and its single consumer. The owner drives the consumer
/// and determines its lifetime independently of individual terminal sockets.
pub fn observer_channel(
    lookup: TerminalSessionLookup,
    reducer: Arc<dyn TurnReducer>,
) -> (MediatedInterruptObserver, impl Future<Output = ()> + Send) {
    let (ingress, receiver) = mpsc::channel(INGRESS_CAPACITY);
    let epoch = Arc::new(AtomicU64::new(0));
    let observer = MediatedInterruptObserver {
        ingress,
        epoch: Arc::clone(&epoch),
    };
    (observer, observe(receiver, epoch, lookup, reducer))
}

async fn observe(
    mut receiver: mpsc::Receiver<Observation>,
    epoch: Arc<AtomicU64>,
    lookup: TerminalSessionLookup,
    reducer: Arc<dyn TurnReducer>,
) {
    let mut candidates: HashMap<Uuid, Candidate> = HashMap::new();
    let mut seen_epoch = 0;
    while let Some(observation) = receiver.recv().await {
        let current_epoch = epoch.load(Ordering::SeqCst);
        if seen_epoch != current_epoch {
            candidates.clear();
            seen_epoch = current_epoch;
        }
        if observation.epoch != current_epoch {
            continue;
        }
        let now = Instant::now();
        candidates.retain(|_, candidate| now < candidate.expires_at);
        let terminal_id = observation.terminal_id;
        match observation.event {
            Event::Interrupt { attachment_id, seq } => {
                candidates.remove(&terminal_id);
                let expires_at = observation.at + CANDIDATE_TTL;
                if now >= expires_at {
                    continue;
                }
                let Some(session) = lookup(terminal_id).await.filter(is_agy) else {
                    continue;
                };
                let Ok(Some(turn)) = reducer.current(session.session_id).await else {
                    continue;
                };
                candidates.insert(
                    terminal_id,
                    Candidate {
                        attachment_id,
                        session_id: session.session_id,
                        turn,
                        seq,
                        expires_at,
                        output: String::new(),
                    },
                );
            }
            Event::InterveningInput => {
                candidates.remove(&terminal_id);
            }
            Event::Output {
                attachment_id,
                text,
            } => {
                let Some(candidate) = candidates
                    .get_mut(&terminal_id)
                    .filter(|candidate| candidate.attachment_id == attachment_id)
                else {
                    continue;
                };
                let Some(output) = text else {
                    candidate.output.clear();
                    continue;
                };
                if !still_current(terminal_id, candidate, &lookup, reducer.as_ref()).await {
                    candidates.remove(&terminal_id);
                    continue;
                }
                candidate.output.push_str(&output);
                candidate.output.drain(..tail_start(&candidate.output));
                if !has_confirmation(&candidate.output) {
                    continue;
                }
                let Some(candidate) = candidates.remove(&terminal_id) else {
                    continue;
                };
                if Instant::now() < candidate.expires_at
                    && epoch.load(Ordering::SeqCst) == current_epoch
                {
                    let cursor = Cursor::try_from(&Json::Int(candidate.seq.to_string())).ok();
                    let _ = reducer
                        .end_turn(
                            candidate.session_id,
                            TurnDisposition::UserInterrupted,
                            TurnEvidence {
                                source: "mediated_terminal".into(),
                                generation: Some(candidate.turn.generation),
                                provider_turn_key: candidate.turn.provider_turn_key,
                                request_id: None,
                                cursor,
                                event_time: Utc::now(),
                            },
                        )
                        .await;
                }
            }
        }
    }
}

fn is_agy(session: &ObservedTerminalSession) -> bool {
    session.source.eq_ignore_ascii_case("agy")
}

async fn still_current(
    terminal_id: Uuid,
    candidate: &Candidate,
    lookup: &TerminalSessionLookup,
    reducer: &dyn TurnReducer,
) -> bool {
    if !lookup(terminal_id).await.is_some_and(|session| {
        session.session_id == candidate.session_id && session.active && is_agy(&session)
    }) {
        return false;
    }
    matches!(reducer.current(candidate.session_id).await, Ok(Some(turn)) if turn == candidate.turn)
}

fn tail_start(text: &str) -> usize {
    text.char_indices()
        .rev()
        .nth(OUTPUT_TAIL_CHARS - 1)
        .map_or(0, |(index, _)| index)
}

fn has_confirmation(text: &str) -> bool {
    let mut visible = String::with_capacity(text.len());
    let mut chars = text.char_indices().peekable();
    while let Some((index, character)) = chars.next() {
        if character == '\u{1b}' {
            let end = index + escape_len(&text.as_bytes()[index..]);
            while chars.next_if(|(offset, _)| *offset < end).is_some() {}
        } else if !character.is_ascii_control() || matches!(character, '\t' | '\n' | '\r') {
            visible.push(character.to_ascii_lowercase());
        }
    }
    visible.match_indices("interrupted").any(|(index, word)| {
        let boundary = visible[..index]
            .chars()
            .next_back()
            .is_none_or(|previous| !previous.is_alphanumeric() && previous != '_');
        boundary
            && visible[index + word.len()..]
                .trim_start()
                .strip_prefix(['·', ':', '-'])
                .is_some_and(|rest| {
                    rest.trim_start()
                        .starts_with("what should antigravity cli do instead?")
                })
    })
}

fn escape_len(bytes: &[u8]) -> usize {
    match bytes.get(1) {
        Some(b'[') => {
            let mut end = 2;
            while matches!(bytes.get(end), Some(0x30..=0x3f)) {
                end += 1;
            }
            while matches!(bytes.get(end), Some(0x20..=0x2f)) {
                end += 1;
            }
            if matches!(bytes.get(end), Some(0x40..=0x7e)) {
                end + 1
            } else {
                1
            }
        }
        Some(0x40..=0x5a | 0x5c..=0x5f) => 2,
        _ => 1,
    }
}
