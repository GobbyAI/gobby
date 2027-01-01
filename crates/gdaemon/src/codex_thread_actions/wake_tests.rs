use std::collections::VecDeque;

use chrono::{DateTime, Utc};
use serde_json::{Value, json};

use crate::session_liveness::codex_shared::{
    CodexConnectionGeneration, CodexThreadState, CodexWorkerEvidence,
};

use super::*;

const BUDGET: Duration = Duration::from_secs(5);
const SUBMISSION: &str = "our-queue-entry";
const WORKER: Seat = Seat {
    pid: 20,
    create_time: 100.0,
};

enum Step {
    Read,
    Replace {
        succeeds: bool,
    },
    Add {
        reply: Result<(), CheckedActionError>,
        delay: Duration,
    },
    Queue {
        cursor: Option<&'static str>,
        next: Option<&'static str>,
        has_exact: bool,
        delay: Duration,
    },
    Turns {
        delivered: bool,
        delay: Duration,
    },
    Delete(bool),
}

struct Fixture {
    record: Option<StoredWake>,
    steps: VecDeque<Step>,
    adds: usize,
    writes: usize,
    admitted: bool,
    read_at: Option<tokio::time::Instant>,
}

impl Fixture {
    fn new(record: Option<StoredWake>, steps: impl Into<VecDeque<Step>>) -> Self {
        Self {
            record,
            steps: steps.into(),
            adds: 0,
            writes: 0,
            admitted: true,
            read_at: None,
        }
    }

    fn finish(&self) {
        assert!(self.steps.is_empty(), "required wake operation was skipped");
    }
}

impl CheckedWakeRecovery for Fixture {
    async fn queue_page(
        &mut self,
        cursor: Option<&str>,
    ) -> Result<QueuePage, CodexThreadActionError> {
        let Some(Step::Queue {
            cursor: expected,
            next,
            has_exact,
            delay,
        }) = self.steps.pop_front()
        else {
            panic!("unexpected queue read");
        };
        assert_eq!(cursor, expected);
        tokio::time::sleep(delay).await;
        let mut data = vec![submission("another-entry", &Uuid::from_u128(6).to_string())];
        if has_exact {
            let id = self.record.as_ref().unwrap().message_id;
            data.push(submission(SUBMISSION, &id.to_string()));
        }
        Ok(serde_json::from_value(json!({"data": data, "nextCursor": next})).unwrap())
    }

    async fn recent_turns(&mut self) -> Result<Vec<RecentTurn>, CodexThreadActionError> {
        let Some(Step::Turns { delivered, delay }) = self.steps.pop_front() else {
            panic!("unexpected history read");
        };
        tokio::time::sleep(delay).await;
        if !delivered {
            return Ok(vec![]);
        }
        let id = self.record.as_ref().unwrap().message_id;
        Ok(vec![
            serde_json::from_value(json!({
                "id": "our-turn",
                "items": [{"type": "userMessage", "clientId": id}],
            }))
            .unwrap(),
        ])
    }

    async fn remove(&mut self, submission_id: &str) -> Result<bool, CodexThreadActionError> {
        let Some(Step::Delete(deleted)) = self.steps.pop_front() else {
            panic!("unexpected queue deletion");
        };
        assert_eq!(submission_id, SUBMISSION);
        Ok(deleted)
    }
}

impl CheckedWake for Fixture {
    async fn preflight_add(&mut self) -> Result<(), CheckedActionError> {
        if self.admitted {
            Ok(())
        } else {
            Err(CheckedActionError::AuthorityRefused)
        }
    }

    async fn read_record(&mut self) -> anyhow::Result<Option<StoredWake>> {
        assert!(matches!(self.steps.pop_front(), Some(Step::Read)));
        self.read_at = Some(tokio::time::Instant::now());
        Ok(self.record.clone())
    }

    async fn replace_record(
        &mut self,
        expected: Option<Uuid>,
        next: Option<&StoredWake>,
    ) -> anyhow::Result<()> {
        let Some(Step::Replace { succeeds }) = self.steps.pop_front() else {
            panic!("unexpected record change");
        };
        assert_eq!(
            expected,
            self.record.as_ref().map(|record| record.message_id)
        );
        self.writes += 1;
        anyhow::ensure!(succeeds, "fixture write failed");
        self.record = next.cloned();
        Ok(())
    }

    async fn enqueue(&mut self, message_id: &str) -> Result<QueuedSubmission, CheckedActionError> {
        let Some(Step::Add { reply, delay }) = self.steps.pop_front() else {
            panic!("unexpected enqueue");
        };
        let stored = self
            .record
            .as_ref()
            .expect("wake must be durable before enqueue");
        assert_eq!(message_id, stored.message_id.to_string());
        self.adds += 1;
        tokio::time::sleep(delay).await;
        reply?;
        Ok(serde_json::from_value(submission(SUBMISSION, message_id)).unwrap())
    }

    fn original_worker_is_dead(&self, _worker: Seat) -> bool {
        false
    }
}

fn submission(id: &str, message_id: &str) -> Value {
    json!({
        "id": id,
        "clientUserMessageId": message_id,
        "input": [{"type": "text", "text": WAKE_PROMPT, "text_elements": []}],
    })
}

fn seat() -> CodexThreadSeatSnapshot {
    CodexThreadSeatSnapshot {
        machine_id: Uuid::from_u128(1),
        session_id: Uuid::from_u128(2),
        terminal_id: Uuid::from_u128(3),
        terminal_epoch: "seat-incarnation".into(),
        row_updated_at: DateTime::<Utc>::UNIX_EPOCH,
        terminal_updated_at: DateTime::<Utc>::UNIX_EPOCH,
        tui: Seat {
            pid: 21,
            create_time: 200.0,
        },
        thread_id: "checked-root".into(),
        worker: CodexWorkerEvidence::Live {
            process: WORKER,
            generation: CodexConnectionGeneration(Uuid::from_u128(4)),
        },
        state: CodexThreadState::Idle,
    }
}

fn pending(seat: &CodexThreadSeatSnapshot) -> StoredWake {
    StoredWake {
        message_id: Uuid::from_u128(5),
        thread_id: seat.thread_id.clone(),
        terminal_id: seat.terminal_id,
        terminal_epoch: seat.terminal_epoch.clone(),
        worker: WORKER,
        generation: Uuid::from_u128(4),
    }
}

#[tokio::test]
async fn stores_before_add_and_reports_delivery_only_for_the_exact_message() {
    let mut port = Fixture::new(
        None,
        [
            Step::Read,
            Step::Replace { succeeds: true },
            Step::Add {
                reply: Ok(()),
                delay: Duration::ZERO,
            },
            Step::Delete(false),
            Step::Turns {
                delivered: true,
                delay: Duration::ZERO,
            },
            Step::Replace { succeeds: true },
        ],
    );
    let outcome = WakeSender::default().send(&seat(), &mut port, BUDGET).await;
    assert_eq!(outcome, WakeOutcome::Delivered);
    assert_eq!(port.adds, 1);
    assert!(port.record.is_none());
    port.finish();
}

#[tokio::test]
async fn failed_record_write_sends_no_provider_request() {
    let mut port = Fixture::new(None, [Step::Read, Step::Replace { succeeds: false }]);
    let outcome = WakeSender::default().send(&seat(), &mut port, BUDGET).await;
    assert_eq!(outcome, WakeOutcome::Refused("codex_thread_unavailable"));
    assert_eq!(port.adds, 0);
    assert!(port.record.is_none());
    port.finish();
}

#[tokio::test]
async fn refused_preflight_leaves_the_durable_record_untouched() {
    let mut port = Fixture::new(
        None,
        [
            Step::Read,
            Step::Replace { succeeds: true },
            Step::Add {
                reply: Err(CheckedActionError::AuthorityRefused),
                delay: Duration::ZERO,
            },
            Step::Replace { succeeds: true },
        ],
    );
    port.admitted = false;
    let outcome = WakeSender::default().send(&seat(), &mut port, BUDGET).await;
    assert_eq!(outcome, WakeOutcome::Refused("codex_thread_unproven"));
    assert_eq!(
        port.writes, 0,
        "refused admission must leave storage untouched"
    );
    assert_eq!(port.adds, 0);
    assert!(port.record.is_none());
}

#[tokio::test]
async fn a_concurrent_turn_gets_no_input_after_exact_cleanup() {
    let mut port = Fixture::new(
        None,
        [
            Step::Read,
            Step::Replace { succeeds: true },
            Step::Add {
                reply: Ok(()),
                delay: Duration::ZERO,
            },
            Step::Delete(true),
            Step::Replace { succeeds: true },
        ],
    );
    let outcome = WakeSender::default().send(&seat(), &mut port, BUDGET).await;
    assert_eq!(outcome, WakeOutcome::Refused("codex_turn_open"));
    assert_eq!(port.adds, 1);
    assert!(port.record.is_none());
    port.finish();
}

#[tokio::test]
async fn ambiguous_add_survives_and_an_empty_read_does_not_retry_it() {
    let sender = WakeSender::default();
    let seat = seat();
    for failure in [
        CodexThreadActionError::UnknownOutcome,
        CodexThreadActionError::InvalidReply,
    ] {
        let mut port = Fixture::new(
            None,
            [
                Step::Read,
                Step::Replace { succeeds: true },
                Step::Add {
                    reply: Err(CheckedActionError::Provider(failure)),
                    delay: Duration::ZERO,
                },
            ],
        );
        let outcome = sender.send(&seat, &mut port, BUDGET).await;
        assert_eq!(outcome, WakeOutcome::Indeterminate);
        assert_eq!(port.adds, 1);
        port.finish();
        let stored = port
            .record
            .take()
            .expect("uncertain submission must remain durable");
        let message_id = stored.message_id;
        assert_eq!(stored.thread_id, seat.thread_id);
        assert_eq!(stored.terminal_id, seat.terminal_id);
        assert_eq!(stored.terminal_epoch, seat.terminal_epoch);
        assert_eq!(stored.worker, WORKER);
        assert_eq!(stored.generation, Uuid::from_u128(4));
        let mut port = Fixture::new(
            Some(stored),
            [
                Step::Read,
                Step::Queue {
                    cursor: None,
                    next: None,
                    has_exact: false,
                    delay: Duration::ZERO,
                },
                Step::Turns {
                    delivered: false,
                    delay: Duration::ZERO,
                },
            ],
        );
        let reconnected = CodexThreadSeatSnapshot {
            worker: CodexWorkerEvidence::Live {
                process: WORKER,
                generation: CodexConnectionGeneration(Uuid::from_u128(7)),
            },
            ..seat.clone()
        };
        let outcome = WakeSender::default()
            .send(&reconnected, &mut port, BUDGET)
            .await;
        assert_eq!(outcome, WakeOutcome::Indeterminate);
        assert_eq!(port.adds, 0);
        assert_eq!(port.record.as_ref().unwrap().message_id, message_id);
        port.finish();
    }
}

#[tokio::test]
async fn recovers_the_exact_old_wake_before_reserving_a_new_one() {
    let seat = seat();
    let mut port = Fixture::new(
        Some(pending(&seat)),
        [
            Step::Read,
            Step::Queue {
                cursor: None,
                next: None,
                has_exact: true,
                delay: Duration::ZERO,
            },
            Step::Turns {
                delivered: false,
                delay: Duration::ZERO,
            },
            Step::Delete(true),
            Step::Replace { succeeds: true },
            Step::Replace { succeeds: true },
            Step::Add {
                reply: Err(CheckedActionError::AuthorityRefused),
                delay: Duration::ZERO,
            },
            Step::Replace { succeeds: true },
        ],
    );
    let outcome = WakeSender::default().send(&seat, &mut port, BUDGET).await;
    assert_eq!(outcome, WakeOutcome::Refused("codex_thread_unproven"));
    assert!(port.record.is_none());
    port.finish();
}

#[tokio::test]
async fn different_terminal_incarnation_does_not_reconcile_or_send() {
    let seat = seat();
    let mut stale = pending(&seat);
    stale.terminal_epoch = "previous-incarnation".into();
    let mut port = Fixture::new(Some(stale), [Step::Read]);
    let outcome = WakeSender::default().send(&seat, &mut port, BUDGET).await;
    assert_eq!(outcome, WakeOutcome::Refused("codex_thread_unproven"));
    assert!(port.record.is_some());
    port.finish();
}

#[tokio::test(start_paused = true)]
async fn concurrent_sends_to_one_root_serialize_until_the_first_wake_finishes() {
    let sender = WakeSender::default();
    let seat = seat();
    let add_delay = Duration::from_secs(3);
    let mut first = Fixture::new(
        None,
        [
            Step::Read,
            Step::Replace { succeeds: true },
            Step::Add {
                reply: Err(CheckedActionError::Provider(
                    CodexThreadActionError::UnknownOutcome,
                )),
                delay: add_delay,
            },
        ],
    );
    let mut second = Fixture::new(None, [Step::Read, Step::Replace { succeeds: false }]);
    let (first_outcome, second_outcome) = tokio::join!(
        sender.send(&seat, &mut first, BUDGET),
        sender.send(&seat, &mut second, BUDGET),
    );
    assert_eq!(first_outcome, WakeOutcome::Indeterminate);
    assert_eq!(
        second_outcome,
        WakeOutcome::Refused("codex_thread_unavailable")
    );
    assert!(second.read_at.unwrap() - first.read_at.unwrap() >= add_delay);
    first.finish();
    second.finish();
}

#[tokio::test(start_paused = true)]
async fn pagination_and_history_share_one_deadline() {
    let seat = seat();
    let mut port = Fixture::new(
        Some(pending(&seat)),
        [
            Step::Read,
            Step::Queue {
                cursor: None,
                next: Some("next"),
                has_exact: false,
                delay: Duration::from_secs(1),
            },
            Step::Queue {
                cursor: Some("next"),
                next: None,
                has_exact: false,
                delay: Duration::from_secs(1),
            },
            Step::Turns {
                delivered: true,
                delay: Duration::from_secs(1),
            },
        ],
    );
    let deadline = Duration::from_millis(2500);
    let start = tokio::time::Instant::now();
    let outcome = WakeSender::default().send(&seat, &mut port, deadline).await;
    assert_eq!(outcome, WakeOutcome::Indeterminate);
    assert_eq!(start.elapsed(), deadline);
    assert_eq!(port.adds, 0);
    assert!(port.record.is_some());
    port.finish();
}
