#![cfg(unix)]
//! Native inbound lifecycle witnesses with synthetic adapters and isolated state.

#[path = "common/captures.rs"]
mod captures;
#[path = "common/hub.rs"]
mod hub;
#[path = "inbound_sink/offline_notice.rs"]
mod offline_notice;
#[path = "inbound_sink/question_drain.rs"]
mod question_drain;
#[path = "common/inbound_sink.rs"]
mod support;

use std::fmt::{self, Write};
use std::future::{Future, poll_fn};
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::Duration;

use chrono::Utc;
use gobby_comms::inbound::files::{
    ATTACHMENT_SHA256_KEY, AdmittedFile, AttachmentRecord, AttachmentRoot,
};
use gobby_comms::inbound::{
    InboundIdentity, OperatorQuestionClaim, OperatorQuestionFeedback, TranscribeError, Transcriber,
};
use gobby_comms::model::{CommsIdentity, CommsMessage, Direction};
use gobby_comms::polling::{InboundSink, PollingManager};
use gobby_comms::runtime::RetryPolicy;
use gobby_comms::{retention, store};
use gobby_core::route_family::BoxFut;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use support::{
    CAP, CHANNEL, DESTINATION, Effect, Fetch, Fixture, Insert, OPERATOR_ERROR_MARKER,
    VOICE_TIMEOUT_SECONDS, attachment, inbound, session, telegram,
};

fn row(channel: Uuid, id: &str, direction: Direction, destination: &str) -> CommsMessage {
    CommsMessage {
        id: Uuid::new_v4(),
        channel_id: channel,
        direction,
        content: "previously stored".into(),
        created_at: Utc::now(),
        identity_id: None,
        content_type: "text".into(),
        platform_message_id: Some(id.into()),
        platform_thread_id: None,
        session_id: None,
        status: "received".into(),
        error: None,
        metadata_json: json!({"platform_destination": destination}),
    }
}

#[tokio::test]
async fn typed_destination_and_sender_own_inbound_routing() {
    for provider in ["slack", "discord"] {
        let f = Fixture::new(provider, json!({}), false);
        let mut message = inbound("same", "actual-sender", "actual-room");
        message.metadata.extend(json!({
            "platform_channel_id": "metadata-room", "platform_destination": "metadata-room",
            "channel_id": "metadata-room", "chat_id": "metadata-room", "external_user_id": "metadata-sender"
        }).as_object().unwrap().clone());
        let duplicate = message.clone();
        let other = inbound("same", "actual-sender", "other-room");
        {
            let mut state = f.state.lock().unwrap();
            let channel = state.channel.id;
            state
                .rows
                .push(row(channel, "same", Direction::Inbound, "metadata-room"));
        }
        let handled = f
            .sink
            .handle_inbound(CHANNEL, vec![message, duplicate, other])
            .await
            .expect("handle typed deliveries");
        assert_eq!(handled.len(), 3);
        let state = f.state.lock().unwrap();
        assert_eq!(state.rows.len(), 3);
        let stored = &state.rows[1];
        for key in ["platform_channel_id", "platform_destination"] {
            assert_eq!(stored.metadata_json[key], "actual-room");
        }
        assert_eq!(stored.metadata_json["external_user_id"], "actual-sender");
        assert!(state.identities.contains_key("actual-sender"));
        assert!(!state.identities.contains_key("metadata-sender"));
        assert_eq!(
            state.rows[2].metadata_json["platform_destination"],
            "other-room"
        );
    }
}

#[tokio::test]
async fn telegram_admits_passive_group_and_allowed_dm_only() {
    let f = Fixture::new(
        "telegram",
        json!({
            "allow_from": ["known"],
            "groups": {"-42": {"allow_from": ["known"], "require_mention": true}}
        }),
        false,
    );
    let notices = vec![
        telegram("passive", "known", "group"),
        telegram("denied-group", "unknown", "group"),
        telegram("dm", "known", "private"),
        telegram("denied-dm", "unknown", "private"),
    ];
    let handled = f
        .sink
        .handle_inbound(CHANNEL, notices)
        .await
        .expect("handle allowed and refused Telegram deliveries");
    assert_eq!(handled.len(), 4);
    let state = f.state.lock().unwrap();
    assert_eq!(state.rows.len(), 2);
    assert_eq!(
        state.rows[0].platform_message_id.as_deref(),
        Some("passive")
    );
    assert_eq!(state.rows[0].metadata_json["passive_context"], true);
    assert_eq!(state.rows[1].platform_message_id.as_deref(), Some("dm"));
    assert!(!state.identities.contains_key("unknown"));
}

#[tokio::test]
async fn first_contact_binds_only_one_concurrent_start() {
    use std::future::poll_fn;
    use std::task::Poll;

    let f = Fixture::new("telegram", json!({}), false);
    let gate = std::sync::Arc::new(tokio::sync::Notify::new());
    f.state.lock().unwrap().bind_gate = Some(gate.clone());
    let mut first = telegram("first", "actor-a", "private");
    first.content = "/start".into();
    let mut second = telegram("second", "actor-b", "private");
    second.content = "/start".into();
    let mut a = f.sink.handle_inbound(CHANNEL, vec![first]);
    let mut b = f.sink.handle_inbound(CHANNEL, vec![second]);
    assert!(
        poll_fn(|cx| Poll::Ready(a.as_mut().poll(cx)))
            .await
            .is_pending(),
        "first contact must reach the suspended bind"
    );
    assert_eq!(
        f.state.lock().unwrap().effects,
        [Effect::Bind("actor-a".into())]
    );
    assert!(
        poll_fn(|cx| Poll::Ready(b.as_mut().poll(cx)))
            .await
            .is_pending(),
        "the second delivery waits for the first bind"
    );
    assert_eq!(
        f.state.lock().unwrap().effects,
        [Effect::Bind("actor-a".into())]
    );
    gate.notify_one();
    let (a, b) = tokio::join!(a, b);
    assert_eq!(a.expect("handle first start").len(), 1);
    assert_eq!(b.expect("handle second start").len(), 1);
    let state = f.state.lock().unwrap();
    assert_eq!(state.rows.len(), 1);
    let winner = state.rows[0].metadata_json["external_user_id"]
        .as_str()
        .unwrap();
    assert_eq!(state.channel.config_json["allow_from"], json!([winner]));
    assert_eq!(
        state
            .effects
            .iter()
            .filter(|effect| matches!(effect, Effect::Bind(_)))
            .count(),
        1
    );
}

#[tokio::test]
async fn callback_is_refused_or_accepted_once_before_any_replay() {
    let f = Fixture::new("telegram", json!({"allow_from": ["known"]}), true);
    let mut callback = telegram("callback", "known", "private");
    callback.content_type = "callback".into();
    let target = Uuid::new_v4();
    callback
        .metadata
        .insert("callback_session_id".into(), json!(target));
    let refused = f
        .sink
        .handle_inbound(CHANNEL, vec![callback.clone()])
        .await
        .expect("refuse unsettled callback");
    assert_eq!(refused.len(), 1);
    {
        let mut state = f.state.lock().unwrap();
        assert!(state.rows.is_empty());
        assert_eq!(state.effects, vec![Effect::Settle("callback".into())]);
        state.callback_allowed = true;
    }
    f.sink
        .handle_inbound(CHANNEL, vec![callback.clone()])
        .await
        .expect("handle callback without durable acceptance");
    {
        let mut state = f.state.lock().unwrap();
        assert!(state.rows.is_empty());
        state.effects.clear();
        state.accept_callback = true;
    }
    f.sink
        .handle_inbound(CHANNEL, vec![callback.clone(), callback])
        .await
        .expect("store and dedupe accepted callback");
    let state = f.state.lock().unwrap();
    assert_eq!(state.rows.len(), 1);
    assert_eq!(state.rows[0].session_id, Some(target));
    assert_eq!(state.rows[0].metadata_json["session_route"], "callback");
    for effect in [
        Effect::Settle("callback".into()),
        Effect::Accept("callback".into()),
    ] {
        assert_eq!(
            state
                .effects
                .iter()
                .filter(|actual| **actual == effect)
                .count(),
            1
        );
    }
}

#[tokio::test]
async fn durable_inbound_duplicate_and_outbound_collision_have_no_writes() {
    let f = Fixture::new("slack", json!({}), true);
    let duplicate = inbound("inbound", "actor", "room");
    let refused = inbound("outbound", "actor", "room");
    {
        let mut state = f.state.lock().unwrap();
        let channel = state.channel.id;
        state.rows.extend([
            row(channel, "inbound", Direction::Inbound, "room"),
            row(channel, "outbound", Direction::Outbound, "room"),
        ]);
    }
    let handled = f
        .sink
        .handle_inbound(CHANNEL, vec![duplicate, refused.clone()])
        .await
        .expect("handle durable incumbents");
    assert_eq!(handled.len(), 2);
    assert_eq!(handled[0].content, "previously stored");
    assert_eq!(handled[1].content, refused.content);
    let state = f.state.lock().unwrap();
    assert_eq!(state.rows.len(), 2);
    assert!(state.effects.is_empty());
}

#[tokio::test]
async fn concurrent_duplicate_has_one_durable_winner_and_one_set_of_side_effects() {
    let f = Fixture::new("discord", json!({}), true);
    let message = inbound("overlap", "actor", "room");
    let (first, second) = tokio::join!(
        f.sink.handle_inbound(CHANNEL, vec![message.clone()]),
        f.sink.handle_inbound(CHANNEL, vec![message])
    );
    assert_eq!(first.expect("first concurrent delivery").len(), 1);
    assert_eq!(second.expect("second concurrent delivery").len(), 1);
    let state = f.state.lock().unwrap();
    assert_eq!(state.rows.len(), 1);
    assert_eq!(state.identities.len(), 1);
    assert_eq!(
        state
            .effects
            .iter()
            .filter(|effect| matches!(effect, Effect::Register(_)))
            .count(),
        1
    );
    for expected in [
        Effect::Identity("actor".into()),
        Effect::Insert("overlap".into()),
        Effect::Action("overlap".into()),
        Effect::Event("overlap".into()),
    ] {
        assert_eq!(
            state
                .effects
                .iter()
                .filter(|effect| **effect == expected)
                .count(),
            1
        );
    }
}

#[tokio::test]
async fn insert_conflict_rechecks_direction_and_removes_uncommitted_attachment() {
    for (insert, direction) in [
        (
            Insert::Conflict(Some(Direction::Inbound)),
            Some(Direction::Inbound),
        ),
        (
            Insert::Conflict(Some(Direction::Outbound)),
            Some(Direction::Outbound),
        ),
        (Insert::Conflict(None), None),
        (Insert::Fail("race".into()), None),
    ] {
        let f = Fixture::new("telegram", json!({"allow_from": ["known"]}), false);
        f.state.lock().unwrap().insert = Some(insert);
        f.adapter
            .results
            .lock()
            .unwrap()
            .push_back(Fetch::Bytes(b"fixture".to_vec()));
        let mut message = telegram("race", "known", "private");
        message.attachments.push(attachment("input.txt"));
        let result = f.sink.handle_inbound(CHANNEL, vec![message.clone()]).await;
        if let Some(direction) = direction {
            let handled = result.expect("handle a durable winner");
            assert_eq!(handled.len(), 1);
            match direction {
                Direction::Inbound => assert_eq!(handled[0].content, "durable incumbent"),
                Direction::Outbound => assert_eq!(handled[0].content, message.content),
            }
        } else {
            assert!(result.is_err());
        }
        let state = f.state.lock().unwrap();
        assert_eq!(state.rows.len(), usize::from(direction.is_some()));
        assert!(state.attachments.is_empty());
        assert!(
            !state
                .effects
                .iter()
                .any(|effect| matches!(effect, Effect::Action(_) | Effect::Event(_)))
        );
        assert_eq!(std::fs::read_dir(f.root()).unwrap().count(), 0);
    }
}

#[tokio::test]
async fn indeterminate_insert_keeps_snapshot_and_replay_uses_only_the_durable_parent() {
    for committed in [true, false] {
        let f = Fixture::new("telegram", json!({"allow_from": ["known"]}), false);
        f.state.lock().unwrap().insert = Some(Insert::IndeterminateCommit { committed });
        let mut message = telegram("uncertain", "known", "private");
        message.attachments.push(attachment("file.txt"));
        f.adapter.results.lock().unwrap().extend([
            Fetch::Bytes(b"first attempt".to_vec()),
            Fetch::Bytes(b"replayed bytes".to_vec()),
        ]);

        let error = f
            .sink
            .handle_inbound(CHANNEL, vec![message.clone()])
            .await
            .expect_err("a failed delivery must be retried");
        assert_eq!(error.to_string(), "inbound storage unavailable");
        let (first_parent, first_record) = {
            let state = f.state.lock().unwrap();
            assert!(state.rows.is_empty());
            assert!(state.attachments.is_empty());
            assert!(
                !state
                    .effects
                    .iter()
                    .any(|effect| { matches!(effect, Effect::Action(_) | Effect::Event(_)) })
            );
            let (parent, file) = state.uncertain_attempt.clone().unwrap();
            let record = AttachmentRecord {
                id: file.id,
                message_id: parent.id,
                local_path: file.local_path,
                size_bytes: file.size_bytes,
            };
            (parent, record)
        };
        let root = AttachmentRoot::open(f.files_home.path()).unwrap();
        assert_eq!(
            root.read_snapshot(&first_record, &first_parent, first_parent.channel_id, CAP)
                .unwrap(),
            b"first attempt"
        );

        let first_content = message.content.clone();
        message.content = "replayed".into();
        let handled = f.sink.handle_inbound(CHANNEL, vec![message]).await.unwrap();
        let state = f.state.lock().unwrap();
        assert_eq!(state.rows.len(), 1);
        assert_eq!(state.attachments.len(), 1);
        assert!(f.adapter.results.lock().unwrap().is_empty());
        let durable = &state.rows[0];
        let file = &state.attachments[0];
        let record = AttachmentRecord {
            id: file.id,
            message_id: durable.id,
            local_path: file.local_path.clone(),
            size_bytes: file.size_bytes,
        };
        if committed {
            assert_eq!(handled[0].content, first_content);
            assert_eq!(durable.id, first_parent.id);
            assert_eq!(record.local_path, first_record.local_path);
            assert_eq!(std::fs::read_dir(f.root()).unwrap().count(), 1);
            assert_eq!(
                root.read_snapshot(&record, durable, durable.channel_id, CAP)
                    .unwrap(),
                b"first attempt"
            );
            assert!(
                !state
                    .effects
                    .iter()
                    .any(|effect| { matches!(effect, Effect::Action(_) | Effect::Event(_)) })
            );
        } else {
            assert_eq!(handled[0].content, "replayed");
            assert_ne!(durable.id, first_parent.id);
            assert_ne!(record.local_path, first_record.local_path);
            assert_eq!(std::fs::read_dir(f.root()).unwrap().count(), 2);
            assert_eq!(
                root.read_snapshot(&record, durable, durable.channel_id, CAP)
                    .unwrap(),
                b"replayed bytes"
            );
            assert!(
                root.read_snapshot(&first_record, durable, durable.channel_id, CAP)
                    .is_err()
            );
            let first_record_with_durable_parent = AttachmentRecord {
                message_id: durable.id,
                ..first_record
            };
            assert!(
                root.read_snapshot(
                    &first_record_with_durable_parent,
                    durable,
                    durable.channel_id,
                    CAP
                )
                .is_err()
            );
        }
    }
}

#[tokio::test]
async fn verified_delivery_refuses_a_replacement_channel_before_sink_effects() {
    let f = Fixture::new("slack", json!({}), false);
    let entered = std::sync::Arc::new(tokio::sync::Notify::new());
    let release = std::sync::Arc::new(tokio::sync::Notify::new());
    let selected = {
        let mut state = f.state.lock().unwrap();
        state.channel_gate = Some((entered.clone(), release.clone()));
        state.channel.id
    };
    let sink = f.sink.clone();
    let delivery = tokio::spawn(async move {
        sink.handle_verified_inbound(
            CHANNEL,
            selected,
            vec![inbound("verified", "known", DESTINATION)],
        )
        .await
    });
    tokio::time::timeout(Duration::from_secs(5), entered.notified())
        .await
        .expect("admission reached the storage lookup");
    f.state.lock().unwrap().channel.id = Uuid::new_v4();
    release.notify_one();
    let failure = delivery
        .await
        .unwrap()
        .expect_err("channel identity changed");
    assert_eq!(failure.to_string(), "inbound storage unavailable");
    let state = f.state.lock().unwrap();
    assert!(state.rows.is_empty());
    assert!(state.identities.is_empty());
    assert!(state.attachments.is_empty());
    assert!(state.effects.is_empty());
}

#[tokio::test(start_paused = true)]
async fn failed_insert_withholds_poll_ack_and_retry_handles_partial_batch() {
    let f = Fixture::new("discord", json!({}), true);
    f.state.lock().unwrap().insert = Some(Insert::Fail("two".into()));
    let batch = vec![
        inbound("one", "actor", "room"),
        inbound("two", "actor", "room"),
        inbound("three", "actor", "room"),
    ];
    *f.adapter.next_poll.lock().unwrap() = Some(batch.clone());
    let manager = PollingManager::new(
        f.sink.clone(),
        Duration::from_secs(1),
        RetryPolicy::default(),
    );
    assert!(manager.start_polling(CHANNEL, f.adapter.clone(), None));
    for _ in 0..64 {
        if f.state.lock().unwrap().rows.len() == 2 {
            break;
        }
        tokio::task::yield_now().await;
    }
    manager.stop_polling(CHANNEL).await;
    assert_eq!(
        f.state.lock().unwrap().rows.len(),
        2,
        "store other rows before failing the batch"
    );
    assert!(f.adapter.acknowledgments.lock().unwrap().is_empty());

    let handled = f
        .sink
        .handle_inbound(CHANNEL, batch)
        .await
        .expect("retry complete poll batch");
    assert_eq!(handled.len(), 3);
    let state = f.state.lock().unwrap();
    assert_eq!(state.rows.len(), 3);
    for id in ["one", "two", "three"] {
        assert_eq!(
            state
                .effects
                .iter()
                .filter(|effect| **effect == Effect::Event(id.into()))
                .count(),
            1
        );
    }
}

#[tokio::test]
async fn resolves_and_merges_identity_without_linking_group_session() {
    let f = Fixture::new(
        "telegram",
        json!({"allow_from": ["known"], "group_policy": "open"}),
        true,
    );
    let first = telegram("dm", "known", "private");
    f.sink
        .handle_inbound(CHANNEL, vec![first])
        .await
        .expect("resolve initial identity and session");
    let (identity_id, linked, channel) = {
        let state = f.state.lock().unwrap();
        let identity = &state.identities["known"];
        (
            identity.identity.id,
            identity.identity.session_id.expect("private session link"),
            state.channel.id,
        )
    };
    let mut reuse = telegram("reuse", "known", "private");
    reuse.metadata.insert(
        "conversation_reference".into(),
        json!({"value": "fixture-reference"}),
    );
    let group = telegram("group", "known", "group");
    f.sink
        .handle_inbound(CHANNEL, vec![reuse, group])
        .await
        .expect("reuse and scope sessions");
    let state = f.state.lock().unwrap();
    assert_eq!(state.rows[1].session_id, Some(linked));
    assert_ne!(state.rows[2].session_id, Some(linked));
    assert_eq!(state.rows[2].identity_id, Some(identity_id));
    assert_eq!(state.identities["known"].identity.session_id, Some(linked));
    assert_eq!(
        state.identities["known"].metadata["telegram_dm_conversation_id"],
        DESTINATION
    );
    assert_eq!(
        state.identities["known"].metadata["conversation_reference"]["value"],
        "fixture-reference"
    );
    let registrations: Vec<_> = state
        .effects
        .iter()
        .filter_map(|effect| match effect {
            Effect::Register(key) => Some(key.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        registrations,
        vec![
            format!("comms:{channel}:known"),
            format!("comms:{channel}:group:{DESTINATION}")
        ]
    );
}

#[tokio::test]
async fn disabled_auto_create_preserves_a_sender_without_registering() {
    let f = Fixture::new("slack", json!({}), false);
    f.sink
        .handle_inbound(CHANNEL, vec![inbound("no-session", "actor", "room")])
        .await
        .expect("store without registration");
    let state = f.state.lock().unwrap();
    assert_eq!(state.rows[0].session_id, None);
    assert!(state.rows[0].identity_id.is_some());
    assert!(
        !state
            .effects
            .iter()
            .any(|effect| matches!(effect, Effect::Register(_)))
    );
}

#[tokio::test]
async fn reply_to_live_session_wins_and_dead_reply_falls_through_to_attachment() {
    let f = Fixture::new("telegram", json!({"allow_from": ["known"]}), false);
    let live = Uuid::new_v4();
    let dead = Uuid::new_v4();
    let attached = Uuid::new_v4();
    {
        let mut state = f.state.lock().unwrap();
        let channel = state.channel.id;
        for (source, id, status) in [("live", live, "active"), ("dead", dead, "expired")] {
            let mut outbound = row(channel, source, Direction::Outbound, DESTINATION);
            outbound.session_id = Some(id);
            if source == "live" {
                outbound.metadata_json["platform_message_ids"] = json!(["live", "secondary"]);
            }
            state.rows.push(outbound);
            state.sessions.insert(id, session(id, status));
        }
        state.attached.insert(format!("dm:{DESTINATION}"), attached);
    }
    let messages = ["live", "dead", "secondary"]
        .iter()
        .map(|source| {
            let mut message = telegram(&format!("reply-{source}"), "known", "private");
            message
                .metadata
                .insert("reply_to_message_id".into(), json!(source));
            message
        })
        .collect();
    f.sink
        .handle_inbound(CHANNEL, messages)
        .await
        .expect("route replies and attached sessions");
    let state = f.state.lock().unwrap();
    assert_eq!(state.rows[2].session_id, Some(live));
    assert_eq!(state.rows[2].metadata_json["session_route"], "reply");
    assert_eq!(state.rows[3].session_id, Some(attached));
    assert_eq!(state.rows[3].metadata_json["session_route"], "attached");
    assert_eq!(state.rows[4].session_id, Some(live));
    assert_eq!(state.rows[4].metadata_json["session_route"], "reply");
}

#[tokio::test]
async fn operator_pending_skips_side_effects_but_agent_command_is_exempt() {
    let f = Fixture::new(
        "telegram",
        json!({"allow_from": ["operator"], "operator_project_id": "fixture-project"}),
        true,
    );
    let linked = Uuid::new_v4();
    {
        let mut state = f.state.lock().unwrap();
        let channel = state.channel.id;
        state.sessions.insert(linked, session(linked, "active"));
        state.identities.insert(
            "operator".into(),
            InboundIdentity {
                identity: CommsIdentity {
                    id: Uuid::new_v4(),
                    channel_id: channel,
                    external_user_id: "operator".into(),
                    external_username: None,
                    session_id: Some(linked),
                },
                metadata: Default::default(),
            },
        );
    }
    let normal = telegram("pending", "operator", "private");
    let mut control = telegram("control", "operator", "private");
    control.content = " /agent@fixture_bot show".into();
    f.sink
        .handle_inbound(CHANNEL, vec![normal, control])
        .await
        .expect("store pending and run exempt command");
    let state = f.state.lock().unwrap();
    assert_eq!(state.rows[0].session_id, None);
    assert_eq!(state.rows[0].metadata_json["operator_pending"], true);
    assert_eq!(state.rows[1].session_id, Some(linked));
    assert_ne!(state.rows[1].metadata_json["operator_pending"], true);
    assert!(
        !state
            .effects
            .iter()
            .any(|effect| matches!(effect, Effect::Register(_)))
    );
    assert!(!state.effects.contains(&Effect::Action("pending".into())));
    assert!(!state.effects.contains(&Effect::Event("pending".into())));
    assert!(state.effects.contains(&Effect::Action("control".into())));
}

#[tokio::test]
async fn operator_drain_stops_on_durable_pending_and_idle_resumes_in_order() {
    let f = operator_fixture();
    let target = Uuid::new_v4();
    {
        let mut state = f.state.lock().unwrap();
        state.operator_target = Some(target);
        state.sessions.insert(target, session(target, "active"));
        let channel = state.channel.id;
        state.rows = vec![
            pending_operator_row(channel, "third", 3),
            pending_operator_row(channel, "first", 1),
            pending_operator_row(channel, "second", 2),
        ];
        state.pending_action_failure = Some("second".into());
    }

    f.sink.drain_operator_messages(CHANNEL).await.unwrap();
    assert_eq!(
        operator_calls(&f),
        vec![("first".into(), target), ("second".into(), target)]
    );
    {
        let mut state = f.state.lock().unwrap();
        for row in &state.rows {
            let first = row.platform_message_id.as_deref() == Some("first");
            assert_eq!(row.metadata_json["operator_pending"] == true, !first);
        }
        state.effects.clear();
        state.pending_action_failure = None;
    }

    f.sink.idle(CHANNEL).await.unwrap();
    assert_eq!(
        operator_calls(&f),
        vec![("second".into(), target), ("third".into(), target)]
    );
    assert!(f.state.lock().unwrap().rows.iter().all(|row| {
        row.session_id == Some(target) && row.metadata_json.get("operator_pending").is_none()
    }));
}

/// The next target is the same session after its resume, or another agent the operator chose:
/// the waiting messages go to whichever holds the conversation then.
#[tokio::test]
async fn operator_messages_wait_without_a_target_and_reach_the_next_one_once_in_order() {
    let f = operator_fixture();
    let target = Uuid::new_v4();
    {
        let mut state = f.state.lock().unwrap();
        state.sessions.insert(target, session(target, "active"));
        let channel = state.channel.id;
        state.rows = vec![
            pending_operator_row(channel, "second", 2),
            pending_operator_row(channel, "first", 1),
        ];
    }
    for _ in 0..3 {
        f.sink.drain_operator_messages(CHANNEL).await.unwrap();
    }
    assert!(operator_calls(&f).is_empty());

    f.state.lock().unwrap().operator_target = Some(target);
    for _ in 0..2 {
        f.sink.drain_operator_messages(CHANNEL).await.unwrap();
    }

    assert_eq!(
        operator_calls(&f),
        vec![("first".into(), target), ("second".into(), target)]
    );
}

#[tokio::test]
async fn operator_drain_skips_missing_target_and_prefers_live_reply_session() {
    let f = operator_fixture();
    let reply = Uuid::new_v4();
    let dead = Uuid::new_v4();
    let target = Uuid::new_v4();
    {
        let mut state = f.state.lock().unwrap();
        for (id, status) in [(reply, "active"), (dead, "completed"), (target, "active")] {
            state.sessions.insert(id, session(id, status));
        }
        let channel = state.channel.id;
        let mut live_reply = pending_operator_row(channel, "live-reply", 2);
        live_reply.metadata_json["session_route"] = json!("reply");
        live_reply.session_id = Some(reply);
        let mut dead_reply = pending_operator_row(channel, "dead-reply", 3);
        dead_reply.metadata_json["session_route"] = json!("reply");
        dead_reply.session_id = Some(dead);
        state.rows = vec![
            pending_operator_row(channel, "no-target", 1),
            live_reply,
            dead_reply,
        ];
    }

    f.sink.drain_operator_messages(CHANNEL).await.unwrap();
    assert_eq!(operator_calls(&f), vec![("live-reply".into(), reply)]);
    {
        let mut state = f.state.lock().unwrap();
        assert_eq!(state.rows[0].metadata_json["operator_pending"], true);
        assert_eq!(state.rows[2].metadata_json["operator_pending"], true);
        state.effects.clear();
        state.operator_target = Some(target);
        let channel = state.channel.id;
        let mut second_live_reply = pending_operator_row(channel, "live-again", 4);
        second_live_reply.metadata_json["session_route"] = json!("reply");
        second_live_reply.session_id = Some(reply);
        state.rows.push(second_live_reply);
    }

    f.sink.drain_operator_messages(CHANNEL).await.unwrap();
    assert_eq!(
        operator_calls(&f),
        vec![
            ("no-target".into(), target),
            ("dead-reply".into(), target),
            ("live-again".into(), reply),
        ]
    );
}

#[tokio::test]
async fn operator_lookup_none_skips_reconcile_but_store_error_fails_the_drain() {
    let f = operator_fixture();
    {
        let mut state = f.state.lock().unwrap();
        let channel = state.channel.id;
        state
            .rows
            .push(pending_operator_row(channel, "no-operator-conversation", 1));
        state.operator_conversation = None;
    }

    f.sink.drain_operator_messages(CHANNEL).await.unwrap();
    assert!(operator_calls(&f).is_empty());
    {
        let mut state = f.state.lock().unwrap();
        assert_eq!(state.effects, [Effect::OperatorLookup]);
        assert_eq!(state.rows[0].metadata_json["operator_pending"], true);
        state.effects.clear();
        state.operator_conversation_error = true;
    }

    let error = f
        .sink
        .idle(CHANNEL)
        .await
        .expect_err("operator lookup store failure reaches idle");
    assert!(matches!(
        error.downcast_ref::<store::StoreError>(),
        Some(store::StoreError::Direction)
    ));
    assert_eq!(f.state.lock().unwrap().effects, [Effect::OperatorLookup]);
}

#[tokio::test]
async fn operator_drain_failure_withholds_batch_ack_and_duplicate_retries_it() {
    let f = operator_fixture();
    f.state.lock().unwrap().operator_target_error = true;
    let mut message = telegram("retry-drain", "operator", "private");
    message.platform_destination = "42".into();
    f.sink
        .handle_inbound(CHANNEL, vec![message.clone()])
        .await
        .expect_err("durable inbound rows cannot be acknowledged after a drain error");
    f.sink
        .idle(CHANNEL)
        .await
        .expect_err("idle returns a drain error to the poll loop");
    let target = Uuid::new_v4();
    {
        let mut state = f.state.lock().unwrap();
        assert_eq!(state.rows.len(), 1);
        assert_eq!(state.rows[0].metadata_json["operator_pending"], true);
        state.operator_target_error = false;
        state.operator_target = Some(target);
        state.sessions.insert(target, session(target, "active"));
    }
    let handled = f.sink.handle_inbound(CHANNEL, vec![message]).await.unwrap();
    assert_eq!(handled.len(), 1);
    assert_eq!(f.state.lock().unwrap().rows.len(), 1);
    assert_eq!(operator_calls(&f), vec![("retry-drain".into(), target)]);
}

fn operator_fixture() -> Fixture {
    Fixture::new(
        "telegram",
        json!({"allow_from": ["operator"], "operator_project_id": "fixture-project"}),
        false,
    )
}

#[tokio::test(start_paused = true)]
async fn operator_idle_failure_uses_poll_backoff() {
    let log = Arc::new(Mutex::new(String::new()));
    let _guard = tracing::subscriber::set_default(PollLog(log.clone()));
    let f = operator_fixture();
    f.state.lock().unwrap().operator_target_error = true;
    let manager = PollingManager::new(
        f.sink.clone(),
        Duration::from_secs(60),
        RetryPolicy {
            base: Duration::from_secs(1),
            max: Duration::from_secs(4),
        },
    );
    assert!(manager.start_polling(CHANNEL, f.adapter.clone(), None));
    f.adapter.poll_started.notified().await;
    let retry =
        tokio::time::timeout(Duration::from_secs(2), f.adapter.poll_started.notified()).await;
    manager.stop_polling(CHANNEL).await;
    retry.expect("idle error uses backoff instead of the normal 60-second poll interval");
    assert!(f.adapter.acknowledgments.lock().unwrap().is_empty());
    let output = log.lock().unwrap();
    assert!(output.contains("error polling the channel"), "{output}");
    assert!(!output.contains(OPERATOR_ERROR_MARKER), "{output}");
}

struct PollLog(Arc<Mutex<String>>);

struct PollFields<'a>(&'a mut String);

impl tracing::field::Visit for PollFields<'_> {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn fmt::Debug) {
        write!(self.0, "{field}={value:?} ").expect("log text");
    }
}

impl tracing::Subscriber for PollLog {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        metadata.target() == "gobby_comms::polling"
    }

    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        event.record(&mut PollFields(&mut self.0.lock().unwrap()));
    }

    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

fn pending_operator_row(channel: Uuid, label: &str, order: i64) -> CommsMessage {
    let mut row = row(channel, label, Direction::Inbound, "42");
    row.created_at = chrono::DateTime::from_timestamp(order, 0).unwrap();
    row.metadata_json["chat_id"] = json!("42");
    row.metadata_json["operator_pending"] = json!(true);
    row
}

fn operator_calls(f: &Fixture) -> Vec<(String, Uuid)> {
    f.state
        .lock()
        .unwrap()
        .effects
        .iter()
        .filter_map(|effect| match effect {
            Effect::OperatorAction { label, session } => Some((label.clone(), *session)),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn first_contact_waits_while_operator_drain_holds_the_channel_lock() {
    let f = operator_fixture();
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let target = Uuid::new_v4();
    {
        let mut state = f.state.lock().unwrap();
        let channel = state.channel.id;
        state
            .rows
            .push(pending_operator_row(channel, "being-delivered", 1));
        state.operator_target = Some(target);
        state.sessions.insert(target, session(target, "active"));
        state.operator_action_gate = Some((entered.clone(), release.clone()));
    }
    let sink = f.sink.clone();
    let mut drain = tokio::spawn(async move { sink.drain_operator_messages(CHANNEL).await });
    tokio::select! {
        _ = entered.notified() => {},
        result = &mut drain => panic!("drain finished before the pending delivery: {result:?}"),
    }
    f.state
        .lock()
        .unwrap()
        .channel
        .config_json
        .remove("allow_from");
    let mut start = telegram("contact", "new-operator", "private");
    start.platform_destination = "43".into();
    start.content = "/start".into();
    let mut admit = std::pin::pin!(f.sink.handle_inbound(CHANNEL, vec![start]));
    assert!(poll_fn(|cx| Poll::Ready(admit.as_mut().poll(cx).is_pending())).await);
    assert!(
        !f.state
            .lock()
            .unwrap()
            .effects
            .iter()
            .any(|effect| matches!(effect, Effect::Bind(_)))
    );
    release.notify_one();
    drain.await.unwrap().unwrap();
    assert_eq!(admit.await.unwrap().len(), 1);
    assert!(
        f.state
            .lock()
            .unwrap()
            .effects
            .contains(&Effect::Bind("new-operator".into()))
    );
}

#[tokio::test]
async fn operator_reactions_are_destination_scoped_rows_without_approval_effects() {
    let f = operator_fixture();
    let target = {
        let mut state = f.state.lock().unwrap();
        let mut target = row(state.channel.id, "target", Direction::Outbound, "42");
        target.metadata_json["approval_context"] =
            json!({"run_id": "run", "step_id": "step", "token": "fixture"});
        target.metadata_json["reaction_mappings"] = json!({"thumbsup": "approve"});
        state.rows.push(target.clone());
        target
    };
    let mut first = telegram("reaction-1", "operator", "private");
    first.platform_destination = "42".into();
    first.content_type = "reaction".into();
    first.content = "thumbsup".into();
    first
        .metadata
        .insert("reaction_target_message_id".into(), json!("target"));
    let mut separate = first.clone();
    separate.platform_destination = "43".into();
    let handled = f
        .sink
        .handle_inbound(CHANNEL, vec![first.clone(), first, separate])
        .await
        .unwrap();
    assert_eq!(handled.len(), 3);
    let state = f.state.lock().unwrap();
    let [unchanged, reaction_42, reaction_43] = state.rows.as_slice() else {
        panic!("target and exactly two destination-scoped reactions");
    };
    assert_eq!(unchanged.id, target.id);
    assert_eq!(unchanged.status, target.status);
    assert_eq!(unchanged.metadata_json, target.metadata_json);
    assert_eq!(reaction_42.metadata_json["chat_id"], "42");
    assert_eq!(reaction_43.metadata_json["chat_id"], "43");
    for reaction in [reaction_42, reaction_43] {
        assert_eq!(reaction.content_type, "reaction");
        assert!(reaction.metadata_json.get("operator_pending").is_none());
    }
    assert_eq!(
        state
            .effects
            .iter()
            .filter(|effect| **effect == Effect::Event("reaction-1".into()))
            .count(),
        2
    );
    assert!(
        !state
            .effects
            .iter()
            .any(|effect| matches!(effect, Effect::OperatorAction { .. }))
    );
}

#[tokio::test]
async fn store_operator_recovery_settles_mailbox_rows_and_orders_pending_rows() -> anyhow::Result<()>
{
    let Some(hub) = hub::Fixture::open().await? else {
        return Ok(());
    };
    let captures = hub.plant_captures().await?;
    let seeded = captures
        .iter()
        .find(|row| row["session_id"].is_string())
        .unwrap();
    let session_id: Uuid = serde_json::from_value(seeded["session_id"].clone())?;
    let channel_id: Uuid = serde_json::from_value(seeded["channel_id"].clone())?;
    let settled = pending_operator_row(channel_id, "operator-settled", 1);
    let first = pending_operator_row(channel_id, "operator-first", 2);
    let last = pending_operator_row(channel_id, "operator-last", 3);
    let mut outbound = pending_operator_row(channel_id, "operator-outbound", 4);
    outbound.direction = Direction::Outbound;
    let mut settled = settled;
    settled.metadata_json["attachment_sha256"] = json!({"attachment": "digest"});
    settled.metadata_json["operator_question"] = json!({"kind": "terminal"});
    let mut first = first;
    first.metadata_json["attachment_sha256"] = json!({"another": "digest"});
    for row in [&last, &outbound, &first, &settled] {
        plant_operator_row(&hub, row).await?;
    }
    for (row, message_type) in [(&settled, "telegram_message"), (&first, "message")] {
        hub.client
            .execute(
                "INSERT INTO inter_session_messages
               (id, from_session, to_session, content, sent_at, message_type)
             VALUES ($1, $2, $2, 'fixture', $3, $4)",
                &[&row.id, &session_id, &row.created_at, &message_type],
            )
            .await?;
    }

    let pending = store::recover_operator_messages(&hub.pool, channel_id).await?;
    assert_eq!(
        pending.iter().map(|row| row.id).collect::<Vec<_>>(),
        [first.id, last.id]
    );
    let recovered = store::get_message(&hub.pool, settled.id).await?.unwrap();
    assert_eq!(recovered.session_id, Some(session_id));
    assert!(recovered.metadata_json.get("operator_pending").is_none());
    for key in ["operator_question", "attachment_sha256", "chat_id"] {
        assert_eq!(recovered.metadata_json[key], settled.metadata_json[key]);
    }
    store::complete_operator_message(&hub.pool, first.id, session_id).await?;
    let completed = store::get_message(&hub.pool, first.id).await?.unwrap();
    assert_eq!(completed.session_id, Some(session_id));
    assert!(completed.metadata_json.get("operator_pending").is_none());
    assert_eq!(
        completed.metadata_json["attachment_sha256"],
        first.metadata_json["attachment_sha256"]
    );
    Ok(())
}

#[tokio::test]
async fn store_operator_question_claim_is_conditional_and_internal() -> anyhow::Result<()> {
    let Some(hub) = hub::Fixture::open().await? else {
        return Ok(());
    };
    let captures = hub.plant_captures().await?;
    let seeded = captures
        .iter()
        .find(|row| row["session_id"].is_string())
        .unwrap();
    let session_id: Uuid = serde_json::from_value(seeded["session_id"].clone())?;
    let channel_id: Uuid = serde_json::from_value(seeded["channel_id"].clone())?;
    let mut row = pending_operator_row(channel_id, "operator-claim", 1);
    row.metadata_json["attachment_sha256"] = json!({"attachment": "digest"});
    row.metadata_json["message_thread_id"] = json!("9");
    plant_operator_row(&hub, &row).await?;
    let claim = |channel_id, feedback| OperatorQuestionClaim::Terminal {
        message_id: row.id,
        channel_id,
        chat_id: "42".into(),
        thread_id: Some("9".into()),
        session_id,
        feedback,
    };
    let original = claim(channel_id, OperatorQuestionFeedback::AlreadyResolved);
    assert!(
        !store::claim_operator_question(
            &hub.pool,
            &claim(Uuid::new_v4(), OperatorQuestionFeedback::None)
        )
        .await?
    );
    assert!(store::claim_operator_question(&hub.pool, &original).await?);
    assert!(
        !store::claim_operator_question(
            &hub.pool,
            &claim(channel_id, OperatorQuestionFeedback::ChooseOther)
        )
        .await?
    );

    let claimed = store::get_message(&hub.pool, row.id).await?.unwrap();
    let mut expected = row.metadata_json.clone();
    expected["operator_question"] = serde_json::to_value(&original)?;
    assert_eq!(claimed.metadata_json, expected);
    let projected = serde_json::to_value(&claimed)?;
    assert!(
        projected["metadata_json"]
            .get("operator_question")
            .is_none()
    );
    assert_eq!(projected["metadata_json"]["chat_id"], "42");

    store::complete_operator_message(&hub.pool, row.id, session_id).await?;
    let completed = store::get_message(&hub.pool, row.id).await?.unwrap();
    expected.as_object_mut().unwrap().remove("operator_pending");
    assert_eq!(completed.metadata_json, expected);
    Ok(())
}

/// Two connections claim at once, each for a different waiting row of the conversation.
#[tokio::test]
async fn store_offline_notice_has_one_winner_and_changes_only_the_mark() -> anyhow::Result<()> {
    let Some(hub) = hub::Fixture::open().await? else {
        return Ok(());
    };
    let captures = hub.plant_captures().await?;
    let channel_id: Uuid = serde_json::from_value(captures[0]["channel_id"].clone())?;
    let first = pending_operator_row(channel_id, "first", 1);
    let mut second = pending_operator_row(channel_id, "second", 2);
    second.metadata_json["chat_id"] = json!(42);
    // Neither a marked row of another chat nor a marked row that was delivered counts.
    let mut other_chat = pending_operator_row(channel_id, "other-chat", 3);
    other_chat.metadata_json["chat_id"] = json!("77");
    other_chat.metadata_json["offline_notice"] = json!(true);
    let mut delivered = pending_operator_row(channel_id, "delivered", 4);
    delivered.metadata_json["operator_pending"] = json!(false);
    delivered.metadata_json["offline_notice"] = json!(true);
    for row in [&first, &second, &other_chat, &delivered] {
        plant_operator_row(&hub, row).await?;
    }
    let claim = |channel_id, message_id| {
        store::claim_offline_notice(&hub.pool, channel_id, "dm:42", message_id)
    };
    assert!(!claim(Uuid::new_v4(), first.id).await?);
    assert!(!claim(channel_id, delivered.id).await?);

    hub.client.batch_execute("BEGIN").await?;
    hub.client
        .execute(
            "SELECT 1 FROM comms_channels WHERE id = $1 FOR UPDATE",
            &[&channel_id],
        )
        .await?;
    let both_wait_then_go = async {
        loop {
            hub.client
                .execute("SELECT pg_stat_clear_snapshot()", &[])
                .await?;
            let waiting: i64 = hub
                .client
                .query_one(
                    "SELECT count(*) FROM pg_stat_activity
                     WHERE datname = current_database()
                       AND cardinality(pg_blocking_pids(pid)) > 0",
                    &[],
                )
                .await?
                .get(0);
            if waiting == 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        hub.client.batch_execute("COMMIT").await?;
        anyhow::Ok(())
    };
    let (first_won, second_won, released) = tokio::join!(
        claim(channel_id, first.id),
        claim(channel_id, second.id),
        tokio::time::timeout(Duration::from_secs(5), both_wait_then_go)
    );
    released??;
    let (first_won, second_won) = (first_won?, second_won?);
    assert!(first_won ^ second_won, "{first_won} {second_won}");

    for (row, won) in [(&first, first_won), (&second, second_won)] {
        let mut expected = row.metadata_json.clone();
        if won {
            expected["offline_notice"] = json!(true);
        }
        let stored = store::get_message(&hub.pool, row.id).await?.unwrap();
        assert_eq!(stored.metadata_json, expected);
        assert_eq!(stored.content, row.content);
        assert!(!claim(channel_id, row.id).await?);
    }
    Ok(())
}

async fn plant_operator_row(hub: &hub::Fixture, row: &CommsMessage) -> anyhow::Result<()> {
    hub.client
        .execute(
            "INSERT INTO comms_messages
           (id, channel_id, direction, content, content_type, platform_message_id,
            created_at, status, metadata_json)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
            &[
                &row.id,
                &row.channel_id,
                &row.direction.as_str(),
                &row.content,
                &row.content_type,
                &row.platform_message_id,
                &row.created_at,
                &row.status,
                &row.metadata_json,
            ],
        )
        .await?;
    Ok(())
}

#[tokio::test]
async fn inbound_supplied_operator_question_does_not_become_a_durable_claim() {
    let f = operator_fixture();
    let channel_id = f.state.lock().unwrap().channel.id;
    let mut message = telegram("supplied-claim", "operator", "private");
    message.platform_destination = "42".into();
    message.metadata.insert(
        "operator_question".into(),
        json!({
            "kind": "answer",
            "message_id": Uuid::new_v4(),
            "channel_id": channel_id,
            "chat_id": "42",
            "thread_id": null,
            "session_id": Uuid::new_v4(),
            "interaction_id": Uuid::new_v4(),
            "delivery_message_id": Uuid::new_v4(),
            "question_index": 0,
            "question_key": "subject",
        }),
    );

    let handled = f.sink.handle_inbound(CHANNEL, vec![message]).await.unwrap();
    assert_eq!(handled.len(), 1);
    let state = f.state.lock().unwrap();
    let [row] = state.rows.as_slice() else {
        panic!("exactly one stored operator row");
    };
    assert_eq!(row.metadata_json["operator_pending"], true);
    assert!(row.metadata_json.get("operator_question").is_none());
    assert!(!handled[0].metadata.contains_key("operator_question"));
}

#[tokio::test]
async fn voice_note_without_a_transcriber_is_stored_with_unavailable_status() {
    let f = Fixture::new("telegram", json!({"allow_from": ["known"]}), false);
    let mut note = telegram("voice", "known", "private");
    note.content = "original caption".into();
    note.metadata.insert("voice_note".into(), json!(true));
    note.attachments.push(attachment("fixture.ogg"));
    f.adapter
        .results
        .lock()
        .unwrap()
        .push_back(Fetch::Audio(b"audio fixture".to_vec(), "audio/ogg"));

    let handled = f.sink.handle_inbound(CHANNEL, vec![note]).await.unwrap();
    assert_eq!(handled.len(), 1);
    let state = f.state.lock().unwrap();
    let [row] = state.rows.as_slice() else {
        panic!("one durable voice note");
    };
    assert_eq!(row.content, "original caption");
    assert_eq!(state.attachments.len(), 1);
    assert_eq!(
        row.metadata_json["voice_transcription_status"],
        "unavailable"
    );
}

enum Transcript {
    Text(&'static str),
    Failed,
    Timeout,
}

struct VoiceStub {
    transcript: Transcript,
    calls: Mutex<Vec<(Vec<u8>, String)>>,
    time_budget: Mutex<Option<Duration>>,
}

impl Transcriber for VoiceStub {
    fn available(&self) -> bool {
        true
    }

    fn transcribe<'a>(
        &'a self,
        bytes: &'a [u8],
        mime: &'a str,
        deadline: tokio::time::Instant,
    ) -> BoxFut<'a, Result<String, TranscribeError>> {
        Box::pin(async move {
            *self.time_budget.lock().unwrap() =
                Some(deadline.saturating_duration_since(tokio::time::Instant::now()));
            self.calls
                .lock()
                .unwrap()
                .push((bytes.to_vec(), mime.into()));
            match self.transcript {
                Transcript::Text(text) => Ok(text.into()),
                Transcript::Failed => Err(TranscribeError),
                Transcript::Timeout => std::future::pending().await,
            }
        })
    }
}

fn voice_fixture(transcript: Transcript) -> (Fixture, Arc<VoiceStub>) {
    let transcriber = Arc::new(VoiceStub {
        transcript,
        calls: Mutex::default(),
        time_budget: Mutex::default(),
    });
    let fixture = Fixture::config(
        "telegram",
        json!({"allow_from": ["known"]}),
        false,
        Some(transcriber.clone()),
    );
    (fixture, transcriber)
}

#[tokio::test]
async fn voice_transcribes_first_admitted_audio_bytes_and_persists_changes() {
    let (f, transcriber) = voice_fixture(Transcript::Text("fixture transcript"));
    f.adapter.results.lock().unwrap().extend([
        Fetch::Audio(b"not a voice note".to_vec(), "audio/ogg"),
        Fetch::Bytes(b"text fixture".to_vec()),
        Fetch::Audio(b"first audio".to_vec(), "Audio/OGG"),
        Fetch::Audio(b"second audio".to_vec(), "audio/ogg"),
    ]);
    let mut non_voice = telegram("non-voice", "known", "private");
    non_voice.attachments.push(attachment("non-voice.ogg"));
    let mut voice = telegram("voice", "known", "private");
    voice.content = "original caption".into();
    voice.metadata.insert("voice_note".into(), json!(true));
    voice.attachments = vec![
        attachment("text.txt"),
        attachment("first.ogg"),
        attachment("second.ogg"),
    ];

    f.sink
        .handle_inbound(CHANNEL, vec![non_voice, voice])
        .await
        .unwrap();

    let calls = transcriber.calls.lock().unwrap();
    assert_eq!(
        calls.as_slice(),
        &[(b"first audio".to_vec(), "Audio/OGG".into())]
    );
    let state = f.state.lock().unwrap();
    let [non_voice, voice] = state.rows.as_slice() else {
        panic!("both messages stored");
    };
    assert!(
        non_voice
            .metadata_json
            .get("voice_transcription_status")
            .is_none()
    );
    assert_eq!(voice.content, "fixture transcript");
    assert_eq!(
        voice.metadata_json["voice_note_caption"],
        "original caption"
    );
    assert_eq!(
        voice.metadata_json["voice_transcription_status"],
        "completed"
    );
    let published = &state.attachments[2];
    assert_eq!(std::fs::read(&published.local_path).unwrap(), calls[0].0);
    assert_eq!(published.content_type, calls[0].1);
    assert_eq!(published.sha256, hex::encode(Sha256::digest(&calls[0].0)));
}

async fn assert_voice_outcome(
    transcript: Transcript,
    audio: bool,
    status: &str,
) -> Option<Duration> {
    let (f, transcriber) = voice_fixture(transcript);
    let mut voice = telegram("voice", "known", "private");
    voice.content = "original caption".into();
    voice.metadata.insert("voice_note".into(), json!(true));
    if audio {
        voice.attachments.push(attachment("audio.ogg"));
        f.adapter
            .results
            .lock()
            .unwrap()
            .push_back(Fetch::Audio(b"audio fixture".to_vec(), "audio/ogg"));
    }
    let handled = f.sink.handle_inbound(CHANNEL, vec![voice]).await.unwrap();
    assert_eq!(handled.len(), 1);
    let state = f.state.lock().unwrap();
    let [row] = state.rows.as_slice() else {
        panic!("voice note is durable despite transcription outcome");
    };
    assert_eq!(row.metadata_json["voice_transcription_status"], status);
    assert_eq!(row.content, "original caption");
    assert!(row.metadata_json.get("voice_note_caption").is_none());
    assert_eq!(transcriber.calls.lock().unwrap().len(), usize::from(audio));
    *transcriber.time_budget.lock().unwrap()
}

#[tokio::test]
async fn voice_transcriber_error_is_stored_as_failed() {
    assert_voice_outcome(Transcript::Failed, true, "failed").await;
}

#[tokio::test(start_paused = true)]
async fn voice_transcriber_timeout_is_stored_as_failed() {
    let budget = assert_voice_outcome(Transcript::Timeout, true, "failed").await;
    assert_eq!(budget, Some(Duration::from_secs(VOICE_TIMEOUT_SECONDS)));
}

#[tokio::test]
async fn empty_voice_transcript_is_stored_without_replacing_the_caption() {
    assert_voice_outcome(Transcript::Text(""), true, "empty").await;
}

#[tokio::test]
async fn voice_note_without_an_audio_snapshot_is_stored_as_failed() {
    assert_voice_outcome(Transcript::Text("unexpected"), false, "failed").await;
}

#[tokio::test]
async fn records_opaque_thread_against_the_resolved_session() {
    let f = Fixture::new("slack", json!({}), true);
    let mut message = inbound("threaded", "actor", "room");
    message.platform_thread_id = Some("thread.789".into());
    f.sink
        .handle_inbound(CHANNEL, vec![message])
        .await
        .expect("track thread after routing");
    let state = f.state.lock().unwrap();
    let row = &state.rows[0];
    assert_eq!(row.platform_thread_id.as_deref(), Some("thread.789"));
    assert!(state.effects.contains(&Effect::Thread(
        row.session_id.unwrap(),
        "thread.789".into()
    )));
}

#[tokio::test]
async fn all_session_actions_finish_before_events_for_unconsumed_rows() {
    let f = Fixture::new("slack", json!({}), false);
    f.state.lock().unwrap().consume = Some("consume".into());
    let messages = ["first", "consume", "last"].map(|id| inbound(id, "actor", "room"));
    f.sink
        .handle_inbound(CHANNEL, messages.to_vec())
        .await
        .expect("run actions then events");
    let state = f.state.lock().unwrap();
    let dispatched: Vec<_> = state
        .effects
        .iter()
        .filter(|effect| matches!(effect, Effect::Action(_) | Effect::Event(_)))
        .cloned()
        .collect();
    assert_eq!(
        dispatched,
        vec![
            Effect::Action("first".into()),
            Effect::Action("consume".into()),
            Effect::Action("last".into()),
            Effect::Event("first".into()),
            Effect::Event("last".into()),
        ]
    );
}

#[tokio::test]
async fn snapshots_provider_bytes_without_using_provider_filenames_as_paths() {
    for name in ["../../fixture-escape", "/fixture-escape", "nested/name"] {
        let f = Fixture::new("telegram", json!({"allow_from": ["known"]}), false);
        let bytes = b"fixture bytes";
        f.adapter
            .results
            .lock()
            .unwrap()
            .push_back(Fetch::Bytes(bytes.to_vec()));
        let mut message = telegram("files", "known", "private");
        message.attachments.push(attachment(name));
        f.sink
            .handle_inbound(CHANNEL, vec![message])
            .await
            .expect("store a bounded attachment snapshot");

        let state = f.state.lock().unwrap();
        assert_eq!(state.rows.len(), 1);
        let [attachment] = state.attachments.as_slice() else {
            panic!("one stored attachment")
        };
        let fetches = f.adapter.fetches.lock().unwrap();
        let [(provider_path, cap)] = fetches.as_slice() else {
            panic!("one provider fetch")
        };
        assert_eq!(*cap, CAP);
        assert_eq!(attachment.filename, name);
        let stored_path = std::path::Path::new(&attachment.local_path);
        let relative = stored_path
            .strip_prefix(f.root())
            .expect("absolute locator under storage root");
        assert_eq!(relative.components().count(), 2);
        assert_ne!(stored_path, provider_path);
        assert_eq!(stored_path.parent(), provider_path.parent());
        assert!(!provider_path.exists());
        assert_eq!(std::fs::read(stored_path).unwrap(), bytes);
        assert_eq!(attachment.size_bytes, bytes.len() as u64);
        assert_eq!(attachment.sha256, hex::encode(Sha256::digest(bytes)));
    }
}

#[tokio::test]
async fn attachment_policy_breaches_are_handled_without_a_row_or_consumer_effect() {
    for outcome in [
        Fetch::Bytes(vec![0; CAP as usize + 1]),
        Fetch::PolicyRefused,
        Fetch::Directory,
        Fetch::Symlink(std::path::PathBuf::from("/dev/null")),
    ] {
        let f = Fixture::new("telegram", json!({"allow_from": ["known"]}), false);
        f.adapter.results.lock().unwrap().push_back(outcome);
        let mut message = telegram("policy", "known", "private");
        message.attachments.push(attachment("file.txt"));
        let handled = f
            .sink
            .handle_inbound(CHANNEL, vec![message])
            .await
            .expect("acknowledge a permanent attachment refusal");
        assert_eq!(handled.len(), 1);
        let state = f.state.lock().unwrap();
        assert!(state.rows.is_empty());
        assert!(state.attachments.is_empty());
        assert!(!state.effects.iter().any(|effect| matches!(
            effect,
            Effect::Insert(_) | Effect::Action(_) | Effect::Event(_)
        )));
        assert_eq!(std::fs::read_dir(f.root()).unwrap().count(), 0);
    }
}

#[test]
fn attachment_root_requires_private_owner_permissions() {
    use std::os::unix::fs::PermissionsExt;

    let home = tempfile::tempdir().unwrap();
    let root = home.path().join("comms_attachments");
    std::fs::create_dir(&root).unwrap();
    for mode in [0o750, 0o707] {
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(mode)).unwrap();
        let Err(error) = AttachmentRoot::open(home.path()) else {
            panic!("reject an accessible attachment root")
        };
        assert_eq!(error.to_string(), "attachment refused");
    }
}

#[tokio::test]
async fn provider_fetch_does_not_begin_after_home_or_root_binding_changes() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    for change in ["home-link", "root-link", "home-mode", "root-mode"] {
        let f = Fixture::new("telegram", json!({"allow_from": ["known"]}), false);
        let alternate = tempfile::tempdir().unwrap();
        let parent = if change.starts_with("home") {
            f.files_home.path().to_path_buf()
        } else {
            f.root()
        };
        let held_path = alternate.path().join("original");
        if change.ends_with("link") {
            std::fs::rename(&parent, &held_path).unwrap();
            symlink(&held_path, &parent).unwrap();
        } else {
            std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o770)).unwrap();
        }
        let mut message = telegram("binding", "known", "private");
        message.attachments.push(attachment("file.txt"));
        let result = f.sink.handle_inbound(CHANNEL, vec![message]).await;

        if change.ends_with("link") {
            std::fs::remove_file(&parent).unwrap();
            std::fs::rename(&held_path, &parent).unwrap();
        } else {
            std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        assert_eq!(
            result
                .expect("handle a changed staging ancestor before fetch")
                .len(),
            1
        );
        assert!(f.adapter.fetches.lock().unwrap().is_empty());
        assert!(f.state.lock().unwrap().rows.is_empty());
        assert_eq!(std::fs::read_dir(f.root()).unwrap().count(), 0);
    }
}

#[tokio::test]
async fn transient_provider_write_is_cleaned_and_other_batch_items_are_stored() {
    let f = Fixture::new("telegram", json!({"allow_from": ["known"]}), false);
    f.adapter
        .results
        .lock()
        .unwrap()
        .push_back(Fetch::WriteThenFail);
    let mut attachment_message = telegram("transient", "known", "private");
    attachment_message.attachments.push(attachment("file.txt"));
    let result = f
        .sink
        .handle_inbound(
            CHANNEL,
            vec![attachment_message, telegram("other", "known", "private")],
        )
        .await;
    assert!(result.is_err());
    let state = f.state.lock().unwrap();
    assert_eq!(
        state.rows.len(),
        1,
        "attachment I/O failure must preserve other deliveries"
    );
    assert_eq!(state.rows[0].platform_message_id.as_deref(), Some("other"));
    assert!(state.attachments.is_empty());
    let fetches = f.adapter.fetches.lock().unwrap();
    let [(into, _)] = fetches.as_slice() else {
        panic!("one provider fetch in staging")
    };
    assert_eq!(into.strip_prefix(f.root()).unwrap().components().count(), 2);
    assert!(!into.exists());
    assert_eq!(std::fs::read_dir(f.root()).unwrap().count(), 0);
}

#[tokio::test]
async fn moved_staging_locator_retries_and_cleans_up_the_held_directory() {
    let f = Fixture::new("telegram", json!({"allow_from": ["known"]}), false);
    let detached = f.files_home.path().join("detached-staging");
    f.adapter
        .results
        .lock()
        .unwrap()
        .push_back(Fetch::MoveStaging(detached.clone()));
    let mut message = telegram("moved-staging", "known", "private");
    message.attachments.push(attachment("file.txt"));

    let error = f
        .sink
        .handle_inbound(CHANNEL, vec![message])
        .await
        .expect_err("a published snapshot without its original locator must retry");
    assert_eq!(error.to_string(), "inbound storage unavailable");
    assert_eq!(
        f.adapter.fetches.lock().unwrap().len(),
        1,
        "the provider fetch must run before the publication check"
    );
    let state = f.state.lock().unwrap();
    assert!(state.rows.is_empty());
    assert!(state.attachments.is_empty());
    assert!(
        !state
            .effects
            .iter()
            .any(|effect| matches!(effect, Effect::Insert(_)))
    );
    assert_eq!(std::fs::read_dir(f.root()).unwrap().count(), 0);
    assert_eq!(std::fs::read_dir(detached).unwrap().count(), 0);
}

#[tokio::test]
async fn snapshot_consumers_check_bytes_and_refuse_unbound_locators() {
    use std::os::unix::fs::symlink;

    let f = Fixture::new("telegram", json!({"allow_from": ["known"]}), false);
    let bytes = b"fixture bytes";
    f.adapter
        .results
        .lock()
        .unwrap()
        .push_back(Fetch::Bytes(bytes.to_vec()));
    let mut message = telegram("stored", "known", "private");
    message.attachments.push(attachment("file.txt"));
    f.sink
        .handle_inbound(CHANNEL, vec![message])
        .await
        .expect("create one verified snapshot");
    let (snapshot, parent) = {
        let state = f.state.lock().unwrap();
        (state.attachments[0].clone(), state.rows[0].clone())
    };
    let attachment = AttachmentRecord {
        id: snapshot.id,
        message_id: parent.id,
        local_path: snapshot.local_path,
        size_bytes: snapshot.size_bytes,
    };
    let root = AttachmentRoot::open(f.files_home.path()).unwrap();
    let mut effects = Vec::new();
    let mut consume = |name,
                       attachment: &AttachmentRecord|
     -> Result<(), gobby_comms::inbound::files::AttachmentError> {
        effects.push((
            name,
            root.read_snapshot(attachment, &parent, parent.channel_id, CAP)?,
        ));
        Ok(())
    };
    consume("send", &attachment).expect("consume verified bytes");
    let mut outside = attachment.clone();
    outside.local_path = f
        .files_home
        .path()
        .join("other")
        .to_str()
        .unwrap()
        .to_owned();
    assert!(consume("download", &outside).is_err());
    outside.local_path = f.root().join("../other").to_str().unwrap().to_owned();
    assert!(consume("voice", &outside).is_err());
    std::fs::write(&attachment.local_path, b"changed bytes").unwrap();
    assert!(consume("send", &attachment).is_err());
    std::fs::write(&attachment.local_path, b"another size").unwrap();
    assert!(consume("download", &attachment).is_err());
    std::fs::write(&attachment.local_path, bytes).unwrap();
    let staging = std::path::Path::new(&attachment.local_path)
        .parent()
        .unwrap();
    let former = f.root().join("former");
    std::fs::rename(staging, &former).unwrap();
    symlink(former, staging).unwrap();
    assert!(consume("voice", &attachment).is_err());
    assert_eq!(effects, vec![("send", bytes.to_vec())]);
}

#[tokio::test]
async fn snapshot_digest_is_atomic_internal_and_bound_to_the_stored_inbound_parent()
-> anyhow::Result<()> {
    let Some(db) = hub::Fixture::open().await? else {
        return Ok(());
    };
    db.plant_captures().await?;
    let machine: Uuid = db
        .client
        .query_one("SELECT id FROM machines LIMIT 1", &[])
        .await?
        .get(0);
    let f = Fixture::new("slack", json!({}), false);
    let channel = f.state.lock().unwrap().channel.id;
    db.client.execute("INSERT INTO comms_channels (id, channel_type, name) VALUES ($1, 'slack', 'attachment-witness')", &[&channel]).await?;
    let bytes = b"fixture bytes";
    f.adapter
        .results
        .lock()
        .unwrap()
        .push_back(Fetch::Bytes(bytes.to_vec()));
    let mut message = inbound("atomic", "actor", "room");
    message.sender = None;
    message.attachments.push(attachment("file.txt"));
    message.metadata.insert(
        ATTACHMENT_SHA256_KEY.into(),
        json!({(Uuid::nil().to_string()): "forged"}),
    );
    f.sink
        .handle_inbound(CHANNEL, vec![message])
        .await
        .expect("produce an admitted snapshot");
    let (mut row, files) = {
        let state = f.state.lock().unwrap();
        (state.rows[0].clone(), state.attachments.clone())
    };
    let expected_digest = json!({ (files[0].id.to_string()): hex::encode(Sha256::digest(bytes)) });
    assert_eq!(row.metadata_json[ATTACHMENT_SHA256_KEY], expected_digest);
    // The store writer also strips a caller-supplied copy before inserting its own record.
    row.metadata_json[ATTACHMENT_SHA256_KEY] = json!({(files[0].id.to_string()): "forged"});
    row.metadata_json["operator_question"] = json!({"kind": "terminal"});
    row.metadata_json["operator_pending"] = json!(true);
    let stored = store::persist_inbound_message(&db.pool, machine, &row, &files).await?;
    assert!(stored.is_some());

    let mut rolled_back = row.clone();
    rolled_back.id = Uuid::new_v4();
    rolled_back.platform_message_id = Some("attachment-rollback".into());
    let mut first_attachment = files[0].clone();
    first_attachment.id = Uuid::new_v4();
    // The second insert reuses an attachment primary key from the committed transaction.
    let colliding = [first_attachment, files[0].clone()];
    let failed = store::persist_inbound_message(&db.pool, machine, &rolled_back, &colliding).await;
    let failure = failed.expect_err("a duplicate second attachment must fail the transaction");
    let store::StoreError::Transaction(gobby_core::postgres_pool::TransactionError::Server(error)) =
        failure
    else {
        panic!("expected the attachment INSERT's PostgreSQL error, got {failure:?}");
    };
    let violation = error
        .as_db_error()
        .expect("PostgreSQL constraint violation");
    assert_eq!(
        violation.code(),
        &tokio_postgres::error::SqlState::UNIQUE_VIOLATION
    );
    assert_eq!(violation.constraint(), Some("comms_attachments_pkey"));
    assert!(
        store::get_message(&db.pool, rolled_back.id)
            .await?
            .is_none(),
        "rollback must remove the parent and its digest record"
    );
    let partial: i64 = db
        .client
        .query_one(
            "SELECT count(*) FROM comms_attachments WHERE message_id = $1 OR id = $2",
            &[&rolled_back.id, &colliding[0].id],
        )
        .await?
        .get(0);
    assert_eq!(partial, 0, "rollback must remove the first attachment");

    let stored_row = db.client.query_one("SELECT id, message_id, local_path, size_bytes FROM comms_attachments WHERE message_id = $1", &[&row.id]).await?;
    let size: i32 = stored_row.get("size_bytes");
    let attachment = AttachmentRecord {
        id: stored_row.get("id"),
        message_id: stored_row.get("message_id"),
        local_path: stored_row.get("local_path"),
        size_bytes: u64::try_from(size)?,
    };
    let parent = store::message_by_delivery_key(&db.pool, channel, "room", "atomic")
        .await?
        .expect("read durable parent");
    assert_eq!(attachment.id, files[0].id);
    assert_eq!(parent.metadata_json[ATTACHMENT_SHA256_KEY], expected_digest);
    assert!(parent.metadata_json.get("operator_question").is_none());
    assert_eq!(
        std::path::Path::new(&attachment.local_path)
            .strip_prefix(f.root())?
            .components()
            .count(),
        2
    );
    assert_eq!(std::fs::read(&attachment.local_path)?, bytes);
    assert_eq!(size as usize, bytes.len());
    let projected = serde_json::to_value(&parent)?;
    assert!(
        projected["metadata_json"]
            .get(ATTACHMENT_SHA256_KEY)
            .is_none()
    );
    assert_eq!(projected["metadata_json"]["operator_pending"], true);

    db.client.execute("UPDATE comms_messages SET metadata_json = jsonb_set(metadata_json, '{session_route}', '\"attached\"') - 'operator_pending' WHERE id = $1", &[&row.id]).await?;
    let parent = store::get_message(&db.pool, row.id)
        .await?
        .expect("read parent after named updates");
    assert_eq!(parent.metadata_json[ATTACHMENT_SHA256_KEY], expected_digest);
    assert_eq!(parent.metadata_json["session_route"], "attached");
    assert!(parent.metadata_json.get("operator_pending").is_none());
    let root = AttachmentRoot::open(f.files_home.path())?;
    assert_eq!(
        root.read_snapshot(&attachment, &parent, channel, CAP)?,
        bytes
    );

    let mut attempts = Vec::new();
    let mut wrong_id = attachment.clone();
    wrong_id.id = Uuid::new_v4();
    attempts.push((wrong_id, parent.clone(), channel));
    let mut wrong_parent = parent.clone();
    wrong_parent.id = Uuid::new_v4();
    attempts.push((attachment.clone(), wrong_parent, channel));
    let mut outbound = parent.clone();
    outbound.direction = Direction::Outbound;
    attempts.push((attachment.clone(), outbound, channel));
    attempts.push((attachment.clone(), parent.clone(), Uuid::new_v4()));
    for digest in [
        Value::Null,
        json!({}),
        json!({(attachment.id.to_string()): "a"}),
        json!({(attachment.id.to_string()): "A".repeat(64)}),
        json!({(attachment.id.to_string()): "g".repeat(64)}),
        json!({(attachment.id.to_string()): "a".repeat(64)}),
    ] {
        let mut changed = parent.clone();
        if digest.is_null() {
            changed
                .metadata_json
                .as_object_mut()
                .unwrap()
                .remove(ATTACHMENT_SHA256_KEY);
        } else {
            changed.metadata_json[ATTACHMENT_SHA256_KEY] = digest;
        }
        attempts.push((attachment.clone(), changed, channel));
    }
    let mut effects = Vec::new();
    for (attachment, parent, consumer_channel) in attempts {
        let result = root
            .read_snapshot(&attachment, &parent, consumer_channel, CAP)
            .map(|bytes| effects.push(bytes));
        assert_eq!(result.unwrap_err().to_string(), "attachment refused");
    }
    assert!(effects.is_empty());

    let mut other_writer = row.clone();
    other_writer.id = Uuid::new_v4();
    other_writer.platform_message_id = Some("other-writer".into());
    other_writer.metadata_json[ATTACHMENT_SHA256_KEY] = expected_digest;
    let stored = db
        .pool
        .transaction(None, async |tx| {
            store::insert_message_in(tx, &other_writer).await
        })
        .await?
        .0;
    assert!(stored.metadata_json.get(ATTACHMENT_SHA256_KEY).is_none());
    assert!(stored.metadata_json.get("operator_question").is_none());

    db.client.execute("UPDATE comms_messages SET metadata_json = metadata_json - 'attachment_sha256' WHERE id = $1", &[&row.id]).await?;
    let legacy = store::get_message(&db.pool, row.id)
        .await?
        .expect("legacy shape");
    assert!(
        root.read_snapshot(&attachment, &legacy, channel, CAP)
            .is_err()
    );
    assert_eq!(
        retention::delete_paths(&f.root(), &[attachment.local_path]),
        1
    );
    Ok(())
}

#[test]
fn admitted_file_consumes_the_original_object_after_file_or_parent_rename() {
    let root = tempfile::tempdir().unwrap();
    let nested = root.path().join("nested");
    std::fs::create_dir(&nested).unwrap();
    let path = nested.join("upload.txt");
    std::fs::write(&path, b"original").unwrap();
    let admission = AdmittedFile::open(root.path(), &path).expect("admit a regular file");
    std::fs::rename(&path, nested.join("renamed.txt")).unwrap();
    std::fs::write(&path, b"substitute").unwrap();
    assert_eq!(admission.read(CAP).unwrap(), b"original");

    let admission = AdmittedFile::open(root.path(), &path).unwrap();
    std::fs::rename(&nested, root.path().join("renamed-directory")).unwrap();
    std::fs::create_dir(&nested).unwrap();
    std::fs::write(&path, b"replacement").unwrap();
    assert_eq!(admission.read(CAP).unwrap(), b"substitute");
}

#[test]
fn admitted_file_refuses_unsafe_objects_without_sending_bytes() {
    use std::os::unix::fs::symlink;

    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::NamedTempFile::new().unwrap();
    let nested = root.path().join("directory");
    let link = root.path().join("link");
    let too_large = root.path().join("too-large");
    std::fs::create_dir(&nested).unwrap();
    symlink(outside.path(), &link).unwrap();
    std::fs::write(&too_large, vec![0; CAP as usize + 1]).unwrap();
    let mut sends = Vec::new();
    for path in [outside.path(), &nested, &link, &too_large] {
        let result = AdmittedFile::open(root.path(), path).and_then(|file| file.read(CAP));
        if let Ok(bytes) = result {
            sends.push(bytes);
        }
    }
    assert!(sends.is_empty());
}
