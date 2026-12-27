//! One notice per offline period tells the operator that the agent is offline and that the
//! message is kept.

use std::sync::Arc;

use gobby_comms::inbound::OperatorQuestionFeedback;
use gobby_comms::model::CommsMessage;
use gobby_comms::polling::InboundSink;
use gobby_comms::telegram_http::REQUEST_TIMEOUT;
use serde_json::json;
use tokio::sync::Notify;
use uuid::Uuid;

use super::support::{CHANNEL, Fixture, QuestionEffect, session, telegram};
use super::{operator_calls, operator_fixture, pending_operator_row};

/// The conversation's holder is offline and can resume, and the messages `labels` wait for
/// it, oldest first.
fn offline_fixture(labels: &[&str]) -> Fixture {
    let f = operator_fixture();
    {
        let mut state = f.state.lock().unwrap();
        state.operator_offline = true;
        let channel = state.channel.id;
        state.rows = (1..)
            .zip(labels)
            .map(|(order, label)| pending_operator_row(channel, label, order))
            .collect();
    }
    f
}

async fn drain(f: &Fixture) {
    f.sink.drain_operator_messages(CHANNEL).await.unwrap();
}

/// The chat and thread of every notice sent.
fn notices(f: &Fixture) -> Vec<(String, Option<String>)> {
    f.state
        .lock()
        .unwrap()
        .question_effects
        .iter()
        .filter_map(|effect| match effect {
            QuestionEffect::Feedback(chat, thread, OperatorQuestionFeedback::AgentOffline) => {
                Some((chat.clone(), thread.clone()))
            }
            _ => None,
        })
        .collect()
}

fn to_operator() -> (String, Option<String>) {
    ("42".into(), None)
}

/// The platform ids of the rows that carry the mark.
fn marked(f: &Fixture) -> Vec<String> {
    f.state
        .lock()
        .unwrap()
        .rows
        .iter()
        .filter(|row| row.metadata_json.get("offline_notice").is_some())
        .map(|row| row.platform_message_id.clone().unwrap())
        .collect()
}

fn resume(f: &Fixture) -> Uuid {
    let target = Uuid::new_v4();
    let mut state = f.state.lock().unwrap();
    state.sessions.insert(target, session(target, "active"));
    state.operator_target = Some(target);
    target
}

fn live_reply(f: &Fixture, label: &str, order: i64) -> (CommsMessage, Uuid) {
    let reply = Uuid::new_v4();
    let mut state = f.state.lock().unwrap();
    state.sessions.insert(reply, session(reply, "active"));
    let mut row = pending_operator_row(state.channel.id, label, order);
    row.metadata_json["session_route"] = json!("reply");
    row.session_id = Some(reply);
    (row, reply)
}

#[tokio::test]
async fn several_messages_and_drains_give_one_notice_and_keep_the_messages() {
    let f = offline_fixture(&["first", "second"]);
    let before = f.state.lock().unwrap().rows.clone();
    for _ in 0..3 {
        drain(&f).await;
    }
    {
        let mut state = f.state.lock().unwrap();
        let channel = state.channel.id;
        state.rows.push(pending_operator_row(channel, "third", 3));
    }
    drain(&f).await;

    assert_eq!(notices(&f), vec![to_operator()]);
    assert_eq!(marked(&f), vec!["first"]);
    assert!(operator_calls(&f).is_empty());
    let mut kept = f.state.lock().unwrap().rows[..2].to_vec();
    kept[0]
        .metadata_json
        .as_object_mut()
        .unwrap()
        .remove("offline_notice");
    assert_eq!(kept, before);
}

/// The send reports no failure to the drain, so a notice that failed looks the same here: it
/// is not sent again, and the messages still arrive once and in order.
#[tokio::test]
async fn messages_arrive_once_after_the_resume_and_a_later_offline_period_gives_a_new_notice() {
    let f = offline_fixture(&["first", "second"]);
    drain(&f).await;
    assert_eq!(notices(&f).len(), 1);

    let target = resume(&f);
    for _ in 0..2 {
        drain(&f).await;
    }
    assert_eq!(
        operator_calls(&f),
        vec![("first".into(), target), ("second".into(), target)]
    );
    {
        let state = f.state.lock().unwrap();
        assert!(
            state
                .rows
                .iter()
                .all(|row| row.content == "previously stored")
        );
    }
    assert_eq!(notices(&f).len(), 1);

    {
        let mut state = f.state.lock().unwrap();
        state.operator_target = None;
        let channel = state.channel.id;
        state.rows.push(pending_operator_row(channel, "third", 3));
    }
    for _ in 0..2 {
        drain(&f).await;
    }
    assert_eq!(notices(&f), vec![to_operator(), to_operator()]);
}

#[tokio::test]
async fn notice_goes_to_the_thread_of_the_message_that_waits() {
    let f = offline_fixture(&["first"]);
    f.state.lock().unwrap().rows[0].metadata_json["message_thread_id"] = json!(9);

    drain(&f).await;

    assert_eq!(notices(&f), vec![("42".into(), Some("9".into()))]);
}

#[tokio::test]
async fn no_waiting_message_or_no_holder_gives_no_notice() {
    let empty = offline_fixture(&[]);
    drain(&empty).await;
    assert!(notices(&empty).is_empty());

    let nobody = offline_fixture(&["first"]);
    nobody.state.lock().unwrap().operator_offline = false;
    drain(&nobody).await;
    assert!(notices(&nobody).is_empty());
    assert!(marked(&nobody).is_empty());
}

#[tokio::test]
async fn reply_to_a_live_session_is_delivered_and_never_marked() {
    let f = offline_fixture(&[]);
    let (row, reply) = live_reply(&f, "live-reply", 1);
    f.state.lock().unwrap().rows.push(row);
    drain(&f).await;
    assert_eq!(operator_calls(&f), vec![("live-reply".into(), reply)]);
    assert!(notices(&f).is_empty());

    let (older, _) = live_reply(&f, "older-reply", 2);
    {
        let mut state = f.state.lock().unwrap();
        let channel = state.channel.id;
        state.rows.push(older);
        state.rows.push(pending_operator_row(channel, "waits", 3));
    }
    drain(&f).await;
    assert_eq!(notices(&f), vec![to_operator()]);
    assert_eq!(marked(&f), vec!["waits"]);
}

#[tokio::test]
async fn two_drains_at_once_give_one_notice() {
    let f = offline_fixture(&["first"]);
    let (first, second) = tokio::join!(
        f.sink.drain_operator_messages(CHANNEL),
        f.sink.drain_operator_messages(CHANNEL)
    );
    first.unwrap();
    second.unwrap();
    assert_eq!(notices(&f), vec![to_operator()]);
}

#[tokio::test]
async fn drain_that_loses_the_claim_to_another_process_sends_nothing() {
    let f = offline_fixture(&["first"]);
    let state = f.state.clone();
    f.state.lock().unwrap().notice_claim_hook = Some(Box::new(move || {
        Box::pin(async move {
            state.lock().unwrap().rows[0].metadata_json["offline_notice"] = json!(true);
        })
    }));

    drain(&f).await;

    assert!(f.state.lock().unwrap().notice_claim_hook.is_none());
    assert!(notices(&f).is_empty());
}

#[tokio::test]
async fn failed_claim_sends_nothing_and_does_not_fail_the_drain() {
    let f = offline_fixture(&["first"]);
    let (row, reply) = live_reply(&f, "live-reply", 2);
    {
        let mut state = f.state.lock().unwrap();
        state.rows.push(row);
        state.notice_claim_error = true;
    }

    drain(&f).await;
    assert!(notices(&f).is_empty());
    assert_eq!(operator_calls(&f), vec![("live-reply".into(), reply)]);

    f.state.lock().unwrap().notice_claim_error = false;
    drain(&f).await;
    assert_eq!(notices(&f), vec![to_operator()]);
}

#[tokio::test]
async fn waiting_message_of_another_chat_neither_causes_nor_suppresses_the_notice() {
    let f = offline_fixture(&["other-chat"]);
    f.state.lock().unwrap().rows[0].metadata_json["chat_id"] = json!("77");
    drain(&f).await;
    assert!(notices(&f).is_empty());
    assert!(marked(&f).is_empty());

    {
        let mut state = f.state.lock().unwrap();
        state.rows[0].metadata_json["offline_notice"] = json!(true);
        let channel = state.channel.id;
        state
            .rows
            .push(pending_operator_row(channel, "operator-chat", 2));
    }
    drain(&f).await;
    assert_eq!(notices(&f), vec![to_operator()]);
}

#[tokio::test]
async fn two_channels_give_one_notice_each() {
    let f = offline_fixture(&["first"]);
    drain(&f).await;
    {
        let mut state = f.state.lock().unwrap();
        state.channel.id = Uuid::new_v4();
        let channel = state.channel.id;
        state.rows.push(pending_operator_row(channel, "second", 2));
    }
    for _ in 0..2 {
        drain(&f).await;
    }
    assert_eq!(notices(&f), vec![to_operator(), to_operator()]);
    assert_eq!(marked(&f), vec!["first", "second"]);
}

/// A slow Telegram send must not hold back the channel's next message.
#[tokio::test]
async fn notice_is_sent_after_the_channel_lock_is_released() {
    let f = offline_fixture(&["first"]);
    let (entered, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let channel = {
        let mut state = f.state.lock().unwrap();
        state.feedback_gate = Some((entered.clone(), release.clone()));
        state.channel.id
    };
    let sink = f.sink.clone();
    let mut sending = tokio::spawn(async move { sink.drain_operator_messages(CHANNEL).await });
    tokio::select! {
        _ = entered.notified() => {},
        result = &mut sending => panic!("the drain sent no notice: {result:?}"),
    }

    tokio::select! {
        biased;
        _ = f.sink.binding_lock(channel) => {},
        _ = tokio::task::yield_now() => panic!("the send holds the channel lock"),
    }
    release.notify_one();
    sending.await.unwrap().unwrap();
}

/// The client's own retries can take minutes, and a poll waits for its drain.
#[tokio::test(start_paused = true)]
async fn notice_that_never_finishes_ends_at_its_time_limit() {
    let f = offline_fixture(&["first"]);
    f.state.lock().unwrap().feedback_gate =
        Some((Arc::new(Notify::new()), Arc::new(Notify::new())));
    let started = tokio::time::Instant::now();

    drain(&f).await;

    assert_eq!(started.elapsed(), REQUEST_TIMEOUT);
    drain(&f).await;
    assert_eq!(notices(&f), vec![to_operator()]);
}

/// A sender cannot suppress the notice by setting the mark.
#[tokio::test]
async fn incoming_message_that_carries_the_mark_is_stored_without_it_and_gets_its_notice() {
    let f = offline_fixture(&[]);
    let mut message = telegram("supplied-mark", "operator", "private");
    message.platform_destination = "42".into();
    message.metadata.insert("chat_id".into(), json!("42"));
    message.metadata.insert("offline_notice".into(), json!(1));

    let handled = f.sink.handle_inbound(CHANNEL, vec![message]).await.unwrap();

    assert!(!handled[0].metadata.contains_key("offline_notice"));
    assert_eq!(notices(&f), vec![to_operator()]);
    let state = f.state.lock().unwrap();
    assert_eq!(state.rows.len(), 1);
    // The drain's own mark, not the supplied value.
    assert_eq!(state.rows[0].metadata_json["offline_notice"], true);
}

/// The mark is internal, like the other keys the sink writes: no reader of a message sees it.
#[test]
fn mark_is_not_part_of_a_serialized_message() {
    let mut row = pending_operator_row(Uuid::new_v4(), "first", 1);
    row.metadata_json["offline_notice"] = json!(true);

    let shown = serde_json::to_value(&row).unwrap();

    assert_eq!(shown["metadata_json"].get("offline_notice"), None);
    assert_eq!(shown["metadata_json"]["chat_id"], "42");
}
