use std::collections::VecDeque;

use gobby_agents::messaging::wake::WAKE_PROMPT;
use gobby_core::acp::codex::{CodexThreadActionError, QueuePage, RecentTurn};
use serde_json::{Value, json};

use super::{CheckedWakeRecovery, PriorAdd, Reconciliation, reconcile_wake};

const MESSAGE: &str = "recorded-message";
const SUBMISSION: &str = "recorded-submission";

enum Step {
    Queue(
        Option<&'static str>,
        Result<QueuePage, CodexThreadActionError>,
    ),
    Turns(Result<Vec<RecentTurn>, CodexThreadActionError>),
    Delete(&'static str, Result<bool, CodexThreadActionError>),
}

struct CheckedFixture(VecDeque<Step>);

impl CheckedWakeRecovery for CheckedFixture {
    async fn queue_page(
        &mut self,
        cursor: Option<&str>,
    ) -> Result<QueuePage, CodexThreadActionError> {
        let Some(Step::Queue(expected, result)) = self.0.pop_front() else {
            panic!("unexpected queue read");
        };
        assert_eq!(cursor, expected);
        result
    }

    async fn recent_turns(&mut self) -> Result<Vec<RecentTurn>, CodexThreadActionError> {
        let Some(Step::Turns(result)) = self.0.pop_front() else {
            panic!("unexpected turn read");
        };
        result
    }

    async fn remove(&mut self, submission_id: &str) -> Result<bool, CodexThreadActionError> {
        let Some(Step::Delete(expected, result)) = self.0.pop_front() else {
            panic!("unexpected queue deletion");
        };
        assert_eq!(submission_id, expected);
        result
    }
}

fn queued(id: &str, message_id: &str, text: &str) -> Value {
    json!({
        "id": id,
        "clientUserMessageId": message_id,
        "input": [{"type": "text", "text": text, "text_elements": []}],
    })
}

fn page(data: &[Value], next_cursor: Option<&str>) -> QueuePage {
    serde_json::from_value(json!({"data": data, "nextCursor": next_cursor})).unwrap()
}

fn turn(client_id: &str) -> RecentTurn {
    serde_json::from_value(json!({
        "id": "fixture-turn",
        "items": [{"type": "userMessage", "id": MESSAGE, "clientId": client_id}],
    }))
    .unwrap()
}

async fn witness(steps: Vec<Step>, prior_add: PriorAdd, expected: Reconciliation) {
    let mut port = CheckedFixture(steps.into());
    let outcome = reconcile_wake(&mut port, MESSAGE, prior_add).await;
    assert_eq!(outcome, expected, "reconciliation outcome");
    assert!(
        port.0.is_empty(),
        "reconciliation skipped required evidence"
    );
}

#[tokio::test]
async fn only_the_exact_recorded_input_is_removed_after_both_reads() {
    let same_text = queued("other-submission", "other-message", WAKE_PROMPT);
    let recorded = queued(SUBMISSION, MESSAGE, WAKE_PROMPT);
    witness(
        vec![
            Step::Queue(None, Ok(page(&[same_text], Some("next-page")))),
            Step::Queue(Some("next-page"), Ok(page(&[recorded], None))),
            Step::Turns(Ok(vec![turn("another-message")])),
            Step::Delete(SUBMISSION, Ok(true)),
        ],
        PriorAdd::MayStillArrive,
        Reconciliation::Removed,
    )
    .await;
}

#[tokio::test]
async fn same_message_id_with_different_text_keeps_the_record() {
    let conflicting = queued(SUBMISSION, MESSAGE, "person's queued input");
    witness(
        vec![Step::Queue(None, Ok(page(&[conflicting], None)))],
        PriorAdd::Ended,
        Reconciliation::Indeterminate,
    )
    .await;
}

#[tokio::test]
async fn empty_queue_requires_a_successful_history_read() {
    witness(
        vec![
            Step::Queue(None, Ok(page(&[], None))),
            Step::Turns(Ok(vec![turn("another-message")])),
        ],
        PriorAdd::Ended,
        Reconciliation::Absent,
    )
    .await;
}

#[tokio::test]
async fn absence_does_not_clear_a_wake_whose_add_may_still_arrive() {
    // The caller has no positive completion or worker-death evidence for the prior add.
    witness(
        vec![
            Step::Queue(None, Ok(page(&[], None))),
            Step::Turns(Ok(Vec::new())),
        ],
        PriorAdd::MayStillArrive,
        Reconciliation::Indeterminate,
    )
    .await;
}

#[tokio::test]
async fn only_the_exact_client_id_in_full_history_proves_delivery() {
    witness(
        vec![
            Step::Queue(None, Ok(page(&[], None))),
            Step::Turns(Ok(vec![turn("another-message"), turn(MESSAGE)])),
        ],
        PriorAdd::MayStillArrive,
        Reconciliation::Delivered,
    )
    .await;
}

#[tokio::test]
async fn absence_across_offset_pages_does_not_clear_the_record() {
    let other = queued("other-submission", "other-message", WAKE_PROMPT);
    witness(
        vec![
            Step::Queue(None, Ok(page(&[other], Some("next-page")))),
            Step::Queue(Some("next-page"), Ok(page(&[], None))),
            Step::Turns(Ok(vec![turn("another-message")])),
        ],
        PriorAdd::Ended,
        Reconciliation::Indeterminate,
    )
    .await;
}

#[tokio::test]
async fn false_delete_without_the_recorded_turn_keeps_the_record() {
    let recorded = queued(SUBMISSION, MESSAGE, WAKE_PROMPT);
    witness(
        vec![
            Step::Queue(None, Ok(page(&[recorded], None))),
            Step::Turns(Ok(Vec::new())),
            Step::Delete(SUBMISSION, Ok(false)),
            Step::Turns(Ok(vec![turn("another-message")])),
        ],
        PriorAdd::Ended,
        Reconciliation::Indeterminate,
    )
    .await;
}

#[tokio::test]
async fn incomplete_evidence_keeps_the_record() {
    witness(
        vec![
            Step::Queue(None, Ok(page(&[], Some("next-page")))),
            Step::Queue(
                Some("next-page"),
                Err(CodexThreadActionError::UnknownOutcome),
            ),
        ],
        PriorAdd::Ended,
        Reconciliation::Indeterminate,
    )
    .await;
    witness(
        vec![
            Step::Queue(None, Ok(page(&[], None))),
            Step::Turns(Err(CodexThreadActionError::InvalidReply)),
        ],
        PriorAdd::Ended,
        Reconciliation::Indeterminate,
    )
    .await;
}
