use gobby_comms::inbound::{
    AppliedQuestion, OperatorQuestionClaim, OperatorQuestionFeedback, QuestionRoute,
};
use gobby_comms::model::CommsMessage;
use serde_json::{Value, json};
use uuid::Uuid;

use super::support::{CHANNEL, Fixture, QuestionEffect, session};
use super::{operator_calls, operator_fixture, pending_operator_row};

fn question_row(fixture: &Fixture) -> (CommsMessage, Uuid) {
    let mut state = fixture.state.lock().unwrap();
    let target = Uuid::new_v4();
    state.sessions.insert(target, session(target, "active"));
    state.operator_target = Some(target);
    let mut row = pending_operator_row(state.channel.id, "answer", 1);
    row.metadata_json["message_thread_id"] = json!("9");
    state.rows.push(row.clone());
    (row, target)
}

fn answer_claim(row: &CommsMessage, session_id: Uuid) -> OperatorQuestionClaim {
    OperatorQuestionClaim::Answer {
        message_id: row.id,
        channel_id: row.channel_id,
        session_id,
        chat_id: "42".into(),
        thread_id: Some("9".into()),
        interaction_id: Uuid::new_v4(),
        delivery_message_id: Uuid::new_v4(),
        question_index: 0,
        question_key: "subject".into(),
    }
}

fn terminal_claim(
    row: &CommsMessage,
    session_id: Uuid,
    feedback: OperatorQuestionFeedback,
) -> OperatorQuestionClaim {
    OperatorQuestionClaim::Terminal {
        message_id: row.id,
        channel_id: row.channel_id,
        session_id,
        chat_id: "42".into(),
        thread_id: Some("9".into()),
        feedback,
    }
}

fn feedback(code: OperatorQuestionFeedback) -> QuestionEffect {
    QuestionEffect::Feedback("42".into(), Some("9".into()), code)
}

#[tokio::test]
async fn claimed_answer_completion_failure_replays_before_ordinary_target_checks() {
    for replacement_holder in [None, Some(Uuid::new_v4())] {
        let f = operator_fixture();
        let (row, target) = question_row(&f);
        let claim = answer_claim(&row, target);
        {
            let mut state = f.state.lock().unwrap();
            state
                .question_routes
                .insert(row.id, QuestionRoute::Answer(claim.clone()));
            state
                .question_applications
                .extend([Ok(AppliedQuestion::Applied), Ok(AppliedQuestion::Gone)]);
            state.question_completion_failures = 1;
        }

        f.sink
            .drain_operator_messages(CHANNEL)
            .await
            .expect_err("first completion fails");
        assert!(operator_calls(&f).is_empty());
        let reply_target = Uuid::new_v4();
        {
            let mut state = f.state.lock().unwrap();
            assert_eq!(state.rows[0].metadata_json["operator_pending"], true);
            assert_eq!(
                state.rows[0].metadata_json["operator_question"],
                serde_json::to_value(&claim).unwrap()
            );
            assert_eq!(
                state.question_effects,
                [
                    QuestionEffect::Classify(row.id),
                    QuestionEffect::Claim(row.id),
                    QuestionEffect::Apply(row.id),
                    QuestionEffect::Complete(row.id, target),
                ]
            );
            state.question_effects.clear();
            state.question_routes.clear();
            state.operator_target = replacement_holder;
            state
                .sessions
                .insert(reply_target, session(reply_target, "active"));
            let mut later = pending_operator_row(row.channel_id, "later", 2);
            later.session_id = Some(reply_target);
            later.metadata_json["session_route"] = json!("reply");
            state.rows.push(later);
        }

        f.sink.drain_operator_messages(CHANNEL).await.unwrap();
        assert_eq!(operator_calls(&f), [("later".into(), reply_target)]);
        let state = f.state.lock().unwrap();
        assert!(
            state.rows[0]
                .metadata_json
                .get("operator_pending")
                .is_none()
        );
        assert_eq!(state.rows[0].session_id, Some(target));
        assert_eq!(
            state.question_effects,
            [
                QuestionEffect::Apply(row.id),
                QuestionEffect::Complete(row.id, target),
                feedback(OperatorQuestionFeedback::AlreadyResolved),
                QuestionEffect::Classify(state.rows[1].id),
            ]
        );
    }
}

#[tokio::test]
async fn terminal_completion_failure_preserves_route_and_feedback_until_commit() {
    for code in [
        OperatorQuestionFeedback::None,
        OperatorQuestionFeedback::AlreadyResolved,
    ] {
        let f = operator_fixture();
        let (row, target) = question_row(&f);
        {
            let mut state = f.state.lock().unwrap();
            if code == OperatorQuestionFeedback::None {
                state.rows[0].content.clear();
            }
            state
                .question_routes
                .insert(row.id, QuestionRoute::Terminal(code));
            state.question_completion_failures = 1;
        }

        f.sink
            .drain_operator_messages(CHANNEL)
            .await
            .expect_err("first completion fails");
        {
            let mut state = f.state.lock().unwrap();
            assert_eq!(
                state.rows[0].metadata_json["operator_question"],
                serde_json::to_value(terminal_claim(&row, target, code)).unwrap()
            );
            assert_eq!(
                state.question_effects,
                [
                    QuestionEffect::Classify(row.id),
                    QuestionEffect::Claim(row.id),
                    QuestionEffect::Complete(row.id, target),
                ]
            );
            state.question_effects.clear();
            state.question_routes.clear();
            state.operator_target = Some(Uuid::new_v4());
        }

        f.sink.drain_operator_messages(CHANNEL).await.unwrap();
        assert!(operator_calls(&f).is_empty());
        let state = f.state.lock().unwrap();
        assert!(
            state.rows[0]
                .metadata_json
                .get("operator_pending")
                .is_none()
        );
        assert_eq!(state.rows[0].session_id, Some(target));
        let mut expected = vec![QuestionEffect::Complete(row.id, target)];
        if code != OperatorQuestionFeedback::None {
            expected.push(feedback(code));
        }
        assert_eq!(state.question_effects, expected);
    }
}

#[tokio::test]
async fn question_effect_failure_leaves_claim_for_retry_and_never_forwards() {
    let f = operator_fixture();
    let (row, target) = question_row(&f);
    let claim = answer_claim(&row, target);
    {
        let mut state = f.state.lock().unwrap();
        state
            .question_routes
            .insert(row.id, QuestionRoute::Answer(claim.clone()));
        state.question_applications.extend([
            Err("fixture pending.resolve write failure"),
            Ok(AppliedQuestion::Applied),
        ]);
    }
    f.sink
        .drain_operator_messages(CHANNEL)
        .await
        .expect_err("resolution failure propagates");
    {
        let state = f.state.lock().unwrap();
        assert_eq!(state.rows[0].metadata_json["operator_pending"], true);
        assert_eq!(
            state.rows[0].metadata_json["operator_question"],
            serde_json::to_value(claim).unwrap()
        );
    }
    f.sink.drain_operator_messages(CHANNEL).await.unwrap();
    assert!(operator_calls(&f).is_empty());
    let state = f.state.lock().unwrap();
    assert_eq!(
        state.question_effects,
        [
            QuestionEffect::Classify(row.id),
            QuestionEffect::Claim(row.id),
            QuestionEffect::Apply(row.id),
            QuestionEffect::Apply(row.id),
            QuestionEffect::Complete(row.id, target),
        ]
    );
    assert!(
        state.rows[0]
            .metadata_json
            .get("operator_pending")
            .is_none()
    );
}

#[tokio::test]
async fn stored_claim_after_interruption_applies_once_or_finishes_if_prompt_is_gone() {
    for outcome in [AppliedQuestion::Applied, AppliedQuestion::Gone] {
        let f = operator_fixture();
        let (row, target) = question_row(&f);
        let claim = answer_claim(&row, target);
        {
            let mut state = f.state.lock().unwrap();
            state.rows[0].metadata_json["operator_question"] =
                serde_json::to_value(&claim).unwrap();
            state.operator_target = None;
            state.question_applications.push_back(Ok(outcome));
        }

        f.sink.drain_operator_messages(CHANNEL).await.unwrap();
        f.sink.drain_operator_messages(CHANNEL).await.unwrap();
        assert!(operator_calls(&f).is_empty());
        let state = f.state.lock().unwrap();
        assert!(
            state.rows[0]
                .metadata_json
                .get("operator_pending")
                .is_none()
        );
        assert_eq!(state.rows[0].session_id, Some(target));
        let mut expected = vec![
            QuestionEffect::Apply(row.id),
            QuestionEffect::Complete(row.id, target),
        ];
        if outcome == AppliedQuestion::Gone {
            expected.push(feedback(OperatorQuestionFeedback::AlreadyResolved));
        }
        assert_eq!(state.question_effects, expected);
    }
}

#[tokio::test]
async fn concurrent_question_claim_winner_is_used_without_replacement() {
    let f = operator_fixture();
    let (row, target) = question_row(&f);
    let winner = terminal_claim(&row, target, OperatorQuestionFeedback::ChooseOther);
    {
        let mut state = f.state.lock().unwrap();
        state
            .question_routes
            .insert(row.id, QuestionRoute::Answer(answer_claim(&row, target)));
        state.concurrent_claim = Some(winner.clone());
    }
    f.sink.drain_operator_messages(CHANNEL).await.unwrap();
    assert!(operator_calls(&f).is_empty());
    let state = f.state.lock().unwrap();
    assert_eq!(
        state.rows[0].metadata_json["operator_question"],
        serde_json::to_value(winner).unwrap()
    );
    assert_eq!(
        state.question_effects,
        [
            QuestionEffect::Classify(row.id),
            QuestionEffect::Claim(row.id),
            QuestionEffect::Complete(row.id, target),
            feedback(OperatorQuestionFeedback::ChooseOther),
        ]
    );
}

#[tokio::test]
async fn invalid_stored_question_claims_fail_closed_without_blocking_later_rows() {
    let f = operator_fixture();
    let (first, target) = question_row(&f);
    let invalid = [
        ("message_id", Some(json!(Uuid::new_v4()))),
        ("channel_id", Some(json!(Uuid::new_v4()))),
        ("chat_id", Some(json!("43"))),
        ("thread_id", Some(json!("10"))),
        ("thread_id", None),
        ("unexpected", Some(Value::Null)),
        ("session_id", Some(json!("not-a-uuid"))),
        ("kind", Some(json!("unknown"))),
        ("feedback", Some(json!("unknown"))),
    ];
    {
        let mut state = f.state.lock().unwrap();
        state.rows.clear();
        for (index, (field, value)) in invalid.into_iter().enumerate() {
            let mut row =
                pending_operator_row(first.channel_id, &format!("invalid-{index}"), index as i64);
            row.metadata_json["message_thread_id"] = json!("9");
            let mut claim =
                serde_json::to_value(terminal_claim(&row, target, OperatorQuestionFeedback::None))
                    .unwrap();
            if let Some(value) = value {
                claim[field] = value;
            } else {
                claim.as_object_mut().unwrap().remove(field);
                row.metadata_json
                    .as_object_mut()
                    .unwrap()
                    .remove("message_thread_id");
            }
            row.metadata_json["operator_question"] = claim;
            state.rows.push(row);
        }
        state
            .rows
            .push(pending_operator_row(first.channel_id, "valid-later", 100));
    }

    f.sink.drain_operator_messages(CHANNEL).await.unwrap();
    assert_eq!(operator_calls(&f), [("valid-later".into(), target)]);
    let state = f.state.lock().unwrap();
    let (last, malformed) = state.rows.split_last().unwrap();
    assert!(
        malformed
            .iter()
            .all(|row| row.metadata_json["operator_pending"] == true && row.session_id.is_none())
    );
    assert_eq!(state.question_effects, [QuestionEffect::Classify(last.id)]);
}
