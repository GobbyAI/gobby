//! A2 integration witnesses for the native daemon's Telegram composition.

mod fixtures;
mod keyboard_edit;
mod recorded_sends;
mod review_regressions;
mod session_lookup;

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use gobby_chat::ws_turn::TurnIdentity;
use gobby_comms::adapter::{AdapterError, ChannelAdapter, InboundMessage};
use gobby_comms::inbound::{OperatorQuestionClaim, OperatorQuestionFeedback};
use gobby_comms::model::ChannelConfig;
use gobby_comms::polling::InboundSink;
use gobby_comms::runtime::ActiveChannels;
use gobby_comms::telegram_actions::TelegramActionController;
use gobby_comms::telegram_callbacks::{KeyboardScope, TelegramCallbackRegistry};
use gobby_comms::telegram_inbound::{TelegramBot, parse_telegram_update};
use gobby_core::admission::{Caller, Confinement};
use gobby_core::postgres_pool::Pool;
use serde_json::{Map, Value, json};
use tokio::sync::Notify;
use tokio::time::timeout;
use uuid::Uuid;

use self::fixtures::{
    ActionHost, Adapter, CALLBACK_CHAT, CALLBACK_MESSAGE, CallbackDelivery, CallbackRig, ChatProbe,
    ConfigWriter, HttpLedger, Rig, capture_logs, channel, envelope, telegram_loopback,
};

const CHANNEL: &str = "a2-native-telegram";
const CHAT: &str = "4212";
const PROMPT: &str = "a2-synthetic-private-prompt";
const WAIT: Duration = Duration::from_secs(5);

fn metadata(destination: &str) -> Map<String, Value> {
    Map::from_iter([("platform_destination".into(), json!(destination))])
}

#[tokio::test]
async fn feedback_rejects_a_replacement_and_uses_one_adapter() -> Result<()> {
    let original = Arc::new(Adapter::default());
    let replacement = Arc::new(Adapter::default());
    let rig = Rig::new([
        original.clone() as Arc<dyn ChannelAdapter>,
        replacement.clone() as Arc<dyn ChannelAdapter>,
    ])?;
    let first = channel(CHANNEL, "telegram");
    let second = channel(CHANNEL, "telegram");
    rig.seed_channel(&first).await?;
    rig.activation.runtime().activate(&first).await?;
    let port = rig.activation.question_comms();
    assert!(
        port.is_some(),
        "A2.1: daemon publishes UUID-pinned question feedback"
    );
    let port = port.expect("published question port");
    port.send_question_feedback(CHANNEL, first.id, "initial feedback", metadata(CHAT))
        .await?;
    assert_eq!(original.messages.lock().unwrap().len(), 1);
    assert!(replacement.messages.lock().unwrap().is_empty());

    let entered = Arc::new(Notify::new());
    let resume = Arc::new(Notify::new());
    *original.gate.lock().unwrap() = Some((entered.clone(), resume.clone()));
    let send = port.send_question_feedback(CHANNEL, first.id, "in-flight feedback", metadata(CHAT));
    let reselect = async {
        timeout(WAIT, entered.notified())
            .await
            .context("feedback reached its selected adapter")?;
        let connection = rig.pool.get().await?;
        connection
            .execute(
                "UPDATE comms_channels SET name = 'a2-retired' WHERE id = $1",
                &[&first.id],
            )
            .await?;
        drop(connection);
        rig.seed_channel(&second).await?;
        let outcome = rig.activation.runtime().activate(&second).await;
        resume.notify_one();
        outcome?;
        Ok::<_, anyhow::Error>(())
    };
    let (send, reselect) = timeout(WAIT * 2, async { tokio::join!(send, reselect) }).await?;
    reselect?;
    if send.is_ok() {
        assert_eq!(original.messages.lock().unwrap().len(), 2);
    }
    assert!(replacement.messages.lock().unwrap().is_empty());
    assert!(
        port.send_question_feedback(CHANNEL, first.id, "stale feedback", metadata(CHAT))
            .await
            .is_err()
    );
    assert!(replacement.messages.lock().unwrap().is_empty());
    rig.activation.runtime().stop().await;
    Ok(())
}

#[tokio::test]
async fn callback_ids_are_sink_owned() -> Result<()> {
    let recorder = Arc::new(Adapter::default());
    let selected: Arc<dyn ChannelAdapter> = recorder.clone();
    let rig = Rig::new([selected.clone()])?;
    let telegram = channel(CHANNEL, "telegram");
    rig.seed_channel(&telegram).await?;
    let mut message = envelope("callback-envelope", "callback");
    message
        .metadata
        .insert("conversation_type".into(), json!("private"));
    message
        .metadata
        .insert("callback_decision_id".into(), json!(Uuid::new_v4()));
    message
        .metadata
        .insert("callback_answer_id".into(), json!(Uuid::new_v4()));
    rig.activation
        .inbound()
        .handle_verified_inbound(CHANNEL, telegram.id, vec![message])
        .await
        .map_err(|error| anyhow::anyhow!("verified callback fixture: {error}"))?;
    {
        let settled = rig.actions.settlements.lock().unwrap();
        assert_eq!(
            settled.len(),
            1,
            "verified callback reaches the settlement boundary"
        );
        assert!(
            settled[0]
                .metadata_json
                .get("callback_decision_id")
                .is_none()
        );
        assert!(
            settled[0].metadata_json.get("callback_answer_id").is_none(),
            "A2.2: verified sink strips callback_answer_id before settlement"
        );
    }

    let fixture = CallbackRig::new().await?;
    let destination = CALLBACK_CHAT.to_string();
    let connection = fixture.rig.pool.get().await?;
    connection
        .execute(
            "UPDATE comms_messages SET metadata_json = metadata_json || $2 WHERE id = $1",
            &[
                &fixture.source,
                &json!({"callback_state": "pending", "callback_generation": 3}),
            ],
        )
        .await?;
    drop(connection);
    let telegram_port = fixture
        .rig
        .activation
        .question_comms()
        .context("Telegram keyboard edit port")?;
    telegram_port
        .edit_keyboard_message(
            &fixture.channel.name,
            fixture.source,
            "replacement",
            &destination,
            None,
        )
        .await?;
    let stored = gobby_comms::store::get_message(&fixture.rig.pool, fixture.source)
        .await?
        .context("edited source still stored")?;
    assert_eq!(stored.metadata_json["callback_generation"], 4);
    let expected_message_id = CALLBACK_MESSAGE.to_string();
    assert!(
        fixture
            .ledger
            .0
            .lock()
            .unwrap()
            .iter()
            .any(|(_, method, body)| {
                method == "editMessageText"
                    && body["chat_id"] == destination
                    && body["message_id"].as_str() == Some(expected_message_id.as_str())
            })
    );

    let other = channel("a2-non-telegram", "slack");
    rig.seed_channel(&other).await?;
    let id = rig.seed_outbound(other.id, "4202", CHAT).await?;
    let runtime = rig.activation.runtime();
    runtime.activate(&other).await?;
    let active = runtime
        .active_channel(&other.name)
        .context("live Slack adapter")?;
    assert_eq!(active.config.id, other.id);
    assert!(Arc::ptr_eq(&active.adapter, &selected));
    let port = rig
        .activation
        .question_comms()
        .context("A2 keyboard edit port")?;
    assert_eq!(
        port.edit_keyboard_message(&other.name, id, "replacement", CHAT, None)
            .await,
        Err(AdapterError::Unsupported)
    );
    assert!(recorder.messages.lock().unwrap().is_empty());
    runtime.stop().await;
    Ok(())
}

fn question_metadata(destination: &str, thread: Option<&str>) -> Map<String, Value> {
    let python: Value = serde_json::from_str(include_str!(
        "../../gcomms/tests/fixtures/telegram_questions.json"
    ))
    .unwrap();
    let mut request = metadata(destination);
    request.insert("callback_action".into(), python["question_action"].clone());
    request.insert(
        "callback_ttl_seconds".into(),
        python["question_timeout_seconds"].clone(),
    );
    request.insert(
        "pending_question_id".into(),
        python["interaction_id"].clone(),
    );
    request.insert(
        "inline_keyboard".into(),
        json!([[{"text": "Fixture", "value": "fixture"}]]),
    );
    if let Some(thread) = thread {
        request.insert("thread_id".into(), json!(thread));
    }
    request
}

#[tokio::test]
async fn question_send_preserves_metadata_and_redacts_refusal() -> Result<()> {
    let adapter = Arc::new(Adapter::default());
    let rig = Rig::new([adapter.clone() as Arc<dyn ChannelAdapter>])?;
    let telegram = channel(CHANNEL, "telegram");
    let session = Uuid::new_v4();
    rig.seed_session(session, 17, "active").await?;
    rig.seed_channel(&telegram).await?;
    rig.activation.runtime().activate(&telegram).await?;
    let question = rig.activation.question_comms();
    assert!(
        question.is_some(),
        "A2.7: daemon publishes the question send/store port"
    );
    let port = question.expect("published question port");
    for (destination, thread) in [(CHAT, None), ("-4212", Some("17"))] {
        let metadata = question_metadata(destination, thread);
        let stored = port
            .send_message(CHANNEL, PROMPT, Some(session), metadata.clone())
            .await?;
        assert_eq!(stored.session_id, Some(session));
        assert_eq!(stored.status, "sent");
        let messages = adapter.messages.lock().unwrap();
        let sent = messages
            .last()
            .context("adapter captured the question send")?;
        assert_eq!(sent.platform_destination, destination);
        assert_eq!(sent.platform_thread_id.as_deref(), thread);
        for (key, value) in &metadata {
            assert_eq!(sent.metadata.get(key), Some(value), "metadata key {key}");
        }
    }
    let refused_destination = "a2-refused-chat-sentinel";
    let (refusal, logs) = capture_logs(port.send_message(
        "missing-channel",
        PROMPT,
        Some(session),
        metadata(refused_destination),
    ))
    .await;
    let refusal = refusal.expect_err("question refused by unavailable channel");
    for value in [PROMPT, refused_destination] {
        assert!(!refusal.to_string().contains(value));
        assert!(!format!("{refusal:?}").contains(value));
        assert!(!logs.contains(value));
    }
    assert_eq!(adapter.messages.lock().unwrap().len(), 2);
    rig.activation.runtime().stop().await;
    Ok(())
}

#[tokio::test]
async fn question_reads_use_seeded_channels_bindings_and_destinations() -> Result<()> {
    let adapter = Arc::new(Adapter::default());
    let rig = Rig::new([adapter as Arc<dyn ChannelAdapter>])?;
    let dm_session = Uuid::new_v4();
    let topic_session = Uuid::new_v4();
    rig.seed_session(dm_session, 18, "active").await?;
    rig.seed_session(topic_session, 19, "active").await?;
    let dm = format!("dm:{CHAT}");
    let topic = "topic:-4212:17";
    let mut selected = channel(CHANNEL, "telegram");
    selected.config_json.insert(
        "telegram_agent_targets".into(),
        json!({(&dm): dm_session, (topic): topic_session}),
    );
    let neighbor = channel("a2-neighbor", "telegram");
    rig.seed_channel(&selected).await?;
    rig.seed_channel(&neighbor).await?;
    rig.activation.runtime().activate(&selected).await?;
    let id = rig.seed_outbound(selected.id, "4208", CHAT).await?;
    rig.seed_outbound(neighbor.id, "4208", "4209").await?;
    rig.seed_outbound(selected.id, "4209", CHAT).await?;

    let question = rig.activation.question_comms();
    assert!(
        question.is_some(),
        "A2.8: daemon publishes the storage-backed question port"
    );
    let port = question.expect("published question port");
    let channels = port.list_channels().await?;
    assert!(channels.iter().any(|row| row.id == selected.id));
    assert!(channels.iter().any(|row| row.id == neighbor.id));
    assert_eq!(
        port.channel_by_name(CHANNEL).await?.map(|row| row.id),
        Some(selected.id)
    );
    assert!(port.channel_by_name("a2-unknown").await?.is_none());
    for (destination, session) in [(dm.as_str(), dm_session), (topic, topic_session)] {
        assert_eq!(
            port.attached_destination(selected.id, session)
                .await?
                .as_deref(),
            Some(destination)
        );
        assert_eq!(
            port.attached_session(selected.id, destination).await?,
            Some(session)
        );
        assert_eq!(port.attached_session(neighbor.id, destination).await?, None);
        assert_eq!(port.attached_destination(neighbor.id, session).await?, None);
    }
    assert_eq!(
        port.message_by_platform_id(CHANNEL, "4208", CHAT)
            .await?
            .map(|row| row.id),
        Some(id)
    );
    for (name, platform_id, destination) in [
        (neighbor.name.as_str(), "4208", CHAT),
        (CHANNEL, "4210", CHAT),
        (CHANNEL, "4208", "4209"),
    ] {
        assert!(
            port.message_by_platform_id(name, platform_id, destination)
                .await?
                .is_none()
        );
    }
    rig.activation.runtime().stop().await;
    Ok(())
}

#[tokio::test]
async fn decision_publisher_preserves_live_channel_and_sender_label() -> Result<()> {
    let adapter = Arc::new(Adapter::default());
    let rig = Rig::new([adapter as Arc<dyn ChannelAdapter>])?;
    let selected = channel(CHANNEL, "telegram");
    let mut disabled = channel("a2-disabled", "telegram");
    disabled.enabled = false;
    let session = Uuid::new_v4();
    rig.seed_session_in_project(session, 20, "active", Some("label-responder"))
        .await?;
    rig.seed_channel(&selected).await?;
    rig.seed_channel(&disabled).await?;
    rig.activation.runtime().activate(&selected).await?;
    let publisher = rig.activation.decision_publisher();
    assert!(
        publisher.is_some(),
        "A2.9: daemon publishes its enabled live-channel decision port"
    );
    let publisher = publisher.expect("published decision port");
    assert_eq!(
        publisher.live_channel(selected.id).await.map(|row| row.id),
        Some(selected.id)
    );
    assert!(publisher.live_channel(disabled.id).await.is_none());
    assert!(publisher.live_channel(Uuid::new_v4()).await.is_none());
    assert_eq!(
        publisher
            .sender_label(&selected, Some(session))
            .await?
            .as_deref(),
        Some("Responder (label-responder#20)")
    );
    assert_eq!(
        publisher.sender_label(&selected, None).await?.as_deref(),
        Some("System (gobby)")
    );
    rig.activation.runtime().stop().await;
    Ok(())
}

fn private_message(id: &str, destination: &str) -> InboundMessage {
    let mut message = envelope(id, "text");
    message.platform_destination = destination.into();
    message.sender.as_mut().unwrap().platform_user_id = destination.into();
    message
        .metadata
        .insert("conversation_type".into(), json!("private"));
    message
}

async fn deliver(rig: &Rig, channel: &ChannelConfig, message: InboundMessage) -> Result<()> {
    rig.activation
        .inbound()
        .handle_verified_inbound(&channel.name, channel.id, vec![message])
        .await
        .map_err(|error| anyhow::anyhow!("verified inbound fixture: {error}"))?;
    Ok(())
}

#[tokio::test]
async fn chat_turns_use_the_admitted_caller_and_channel_key() -> Result<()> {
    let mut first = channel(CHANNEL, "telegram");
    first
        .config_json
        .insert("allow_from".into(), json!([CHAT, "4213", "4214"]));
    let second = channel("a2-second-caller", "telegram");
    let mut probe = ChatProbe::default();
    let targets = [&first, &second].map(|channel| TurnIdentity {
        conversation_id: format!("{}:{CHAT}", channel.id),
        project_id: Uuid::new_v4().to_string(),
        session_id: Uuid::new_v4().to_string(),
    });
    let caller_for = |target: &TurnIdentity| {
        Caller::BrowserConfined(Confinement {
            user_id: Uuid::new_v4().to_string(),
            project_id: target.project_id.clone(),
            session_id: Some(target.session_id.clone()),
            run_id: None,
            expires_at: i64::MAX,
        })
    };
    for (channel, target) in [&first, &second].into_iter().zip(&targets) {
        probe
            .targets
            .insert(target.conversation_id.clone(), target.clone());
        probe
            .callers
            .insert((channel.id, CHAT.into()), caller_for(target));
    }
    probe
        .callers
        .insert((first.id, "4214".into()), caller_for(&targets[1]));
    let probe = Arc::new(probe);
    let rig = Rig::with_chat([], Some(probe.inputs()))?;
    rig.seed_channel(&first).await?;
    rig.seed_channel(&second).await?;
    deliver(&rig, &first, private_message("same-conversation", CHAT)).await?;
    assert_eq!(
        *probe.turns.lock().unwrap(),
        targets[..1],
        "A2.3: admitted typed caller reaches its channel-scoped chat turn"
    );
    deliver(&rig, &second, private_message("same-conversation", CHAT)).await?;
    assert_eq!(*probe.turns.lock().unwrap(), targets);

    for (id, sender) in [
        ("denied-policy", "4213"),
        ("different-caller-scope", "4214"),
    ] {
        let mut message = private_message(id, CHAT);
        message.sender.as_mut().unwrap().platform_user_id = sender.into();
        deliver(&rig, &first, message).await?;
    }
    let mut missing = private_message("missing-caller", CHAT);
    missing.sender = None;
    deliver(&rig, &first, missing).await?;
    assert_eq!(*probe.turns.lock().unwrap(), targets);
    assert!(probe.resets.lock().unwrap().is_empty());
    assert!(probe.bindings.lock().unwrap().is_empty());

    for channel in [&first, &second] {
        deliver(&rig, channel, private_message("use-live-binding", CHAT)).await?;
    }
    assert_eq!(*probe.bindings.lock().unwrap(), targets);
    let mut reset = private_message("reset-first", CHAT);
    reset.content = "/reset".into();
    deliver(&rig, &first, reset).await?;
    assert_eq!(*probe.resets.lock().unwrap(), targets[..1]);
    Ok(())
}

#[tokio::test]
async fn telegram_ingress_and_keyboard_reject_untrusted_inputs() -> Result<()> {
    use CallbackDelivery::{Poll, Webhook};

    let fixture = CallbackRig::new().await?;
    for (index, mode) in [Poll, Webhook].into_iter().enumerate() {
        let token = fixture.keyboard(Some(17), "ask_user_question", 100).await?;
        let persisted = callback_state(&fixture).await?;
        let refused = [
            (4213, CALLBACK_CHAT, CALLBACK_MESSAGE, Some(json!(17))),
            (4212, CALLBACK_CHAT - 1, CALLBACK_MESSAGE, Some(json!(17))),
            (4212, CALLBACK_CHAT, CALLBACK_MESSAGE + 1, Some(json!(17))),
            (4212, CALLBACK_CHAT, CALLBACK_MESSAGE, None),
            (4212, CALLBACK_CHAT, CALLBACK_MESSAGE, Some(json!(0))),
            (4212, CALLBACK_CHAT, CALLBACK_MESSAGE, Some(json!("17"))),
            (4212, CALLBACK_CHAT, CALLBACK_MESSAGE, Some(json!(u64::MAX))),
        ];
        for (sender, chat, message, topic) in refused {
            fixture
                .press(mode, &token, sender, chat, message, topic)
                .await?;
            assert_eq!(
                fixture.settlements(),
                index,
                "refused scope never reaches settlement"
            );
        }
        assert_eq!(callback_state(&fixture).await?, persisted);
        fixture
            .press(
                mode,
                &token,
                4212,
                CALLBACK_CHAT,
                CALLBACK_MESSAGE,
                Some(json!(17)),
            )
            .await?;
        assert_eq!(
            fixture.settlements(),
            index + 1,
            "A2.4: the admitted press settles using the still-live token after refusal"
        );
    }
    {
        let observed = fixture.rig.actions.settlements.lock().unwrap();
        for row in observed.iter() {
            assert_eq!(row.channel_id, fixture.channel.id);
            assert_eq!(row.platform_thread_id.as_deref(), Some("17"));
            assert_eq!(
                row.metadata_json["callback_source_id"],
                json!(fixture.source)
            );
            assert_eq!(
                row.metadata_json["callback_session_id"],
                json!(fixture.session)
            );
            assert_eq!(
                row.metadata_json["callback_source_message_id"],
                CALLBACK_MESSAGE.to_string()
            );
        }
    }
    for action in ["ask_user_question", "agent_target"] {
        let before = fixture.settlements();
        let token = fixture.keyboard(None, action, 100).await?;
        fixture
            .press(
                Webhook,
                &token,
                4212,
                CALLBACK_CHAT,
                CALLBACK_MESSAGE,
                Some(Value::Null),
            )
            .await?;
        assert_eq!(
            fixture.settlements(),
            before,
            "a malformed field cannot represent no topic"
        );
        fixture
            .press(Webhook, &token, 4212, CALLBACK_CHAT, CALLBACK_MESSAGE, None)
            .await?;
        assert_eq!(
            fixture.settlements(),
            before + 1,
            "a bound no-topic scope stays usable"
        );
    }
    callback_authorization_races(&fixture).await?;

    let mut callbacks = TelegramCallbackRegistry::new();
    for size in [json!(-1), json!("10"), json!(1e30)] {
        let document = json!({"update_id": 20, "message": {"message_id": 31,
            "chat": {"id": 4212, "type": "private"}, "from": {"id": 4212},
            "document": {"file_id": "fixture-document", "file_size": size}}});
        let parsed = parse_telegram_update(&document, TelegramBot::default(), &mut callbacks)
            .context("valid document with an unknown reported size")?;
        assert_eq!(parsed.attachments.len(), 1);
        assert_eq!(parsed.metadata["telegram_attachment"]["size_bytes"], 0);
    }
    Ok(())
}

async fn callback_session_is_live(pool: &Pool, session: Uuid) -> bool {
    pool.get()
        .await
        .expect("callback session connection")
        .query_one(
            "SELECT status = 'active' FROM sessions WHERE id = $1",
            &[&session],
        )
        .await
        .expect("seeded callback session")
        .get(0)
}

async fn callback_state(fixture: &CallbackRig) -> Result<(Value, i64)> {
    let connection = fixture.rig.pool.get().await?;
    let row = connection
        .query_one(
            "SELECT to_jsonb(source), (SELECT count(*) FROM comms_messages) \
             FROM comms_messages AS source WHERE id = $1",
            &[&fixture.source],
        )
        .await?;
    Ok((row.get(0), row.get(1)))
}

async fn callback_authorization_races(fixture: &CallbackRig) -> Result<()> {
    use std::sync::atomic::Ordering;

    let admitted = |token| {
        fixture.press(
            CallbackDelivery::Webhook,
            token,
            4212,
            CALLBACK_CHAT,
            CALLBACK_MESSAGE,
            Some(json!(17)),
        )
    };
    let before = fixture.settlements();
    let old = fixture.keyboard(Some(17), "ask_user_question", 100).await?;
    let persisted = callback_state(fixture).await?;
    let (decoded, replacement) = race_callback(fixture, admitted(&old), async {
        fixture.keyboard(Some(17), "ask_user_question", 100).await
    })
    .await?;
    assert_eq!(decoded, 0);
    assert_eq!(callback_state(fixture).await?, persisted);
    assert_eq!(
        fixture.settlements(),
        before,
        "stale approval cannot spend a replaced keyboard"
    );
    admitted(&replacement).await?;
    assert_eq!(fixture.settlements(), before + 1);

    let expiring = fixture.keyboard(Some(17), "ask_user_question", 1).await?;
    let persisted = callback_state(fixture).await?;
    race_callback(fixture, admitted(&expiring), async {
        tokio::time::sleep(Duration::from_millis(1100)).await;
        Ok(())
    })
    .await?;
    admitted(&expiring).await?;
    assert_eq!(callback_state(fixture).await?, persisted);
    assert_eq!(
        fixture.settlements(),
        before + 1,
        "expired keyboard stays unconsumed"
    );

    let contested = fixture.keyboard(Some(17), "ask_user_question", 100).await?;
    race_callback(fixture, admitted(&contested), admitted(&contested)).await?;
    assert_eq!(
        fixture.settlements(),
        before + 2,
        "an intervening permitted press wins once"
    );

    let current = fixture.keyboard(Some(17), "ask_user_question", 100).await?;
    let persisted = callback_state(fixture).await?;
    race_callback(fixture, admitted(&current), async {
        fixture.policy.generation.fetch_add(1, Ordering::Release);
        Ok(())
    })
    .await?;
    assert_eq!(
        fixture.settlements(),
        before + 2,
        "stale policy approval cannot consume"
    );
    assert_eq!(callback_state(fixture).await?, persisted);
    admitted(&current).await?;
    assert_eq!(fixture.settlements(), before + 3);

    let live_only = fixture.keyboard(Some(17), "ask_user_question", 100).await?;
    let persisted = callback_state(fixture).await?;
    for status in ["expired", "active"] {
        let connection = fixture.rig.pool.get().await?;
        assert_eq!(
            connection
                .execute(
                    "UPDATE sessions SET status = $2 WHERE id = $1",
                    &[&fixture.session, &status],
                )
                .await?,
            1
        );
        drop(connection);
        let live = usize::from(status == "active");
        assert_eq!(admitted(&live_only).await?, live);
        assert_eq!(fixture.settlements(), before + 3 + live);
        if live == 0 {
            assert_eq!(callback_state(fixture).await?, persisted);
        }
    }

    let retiring = fixture.keyboard(Some(17), "ask_user_question", 100).await?;
    let persisted = callback_state(fixture).await?;
    let replacement = channel(&fixture.channel.name, "telegram");
    let (decoded, ()) = race_callback(fixture, admitted(&retiring), async {
        let connection = fixture.rig.pool.get().await?;
        connection.execute(
            "UPDATE comms_channels SET name = 'a2-retired-callback', enabled = false WHERE id = $1",
            &[&fixture.channel.id],
        ).await?;
        drop(connection);
        fixture.rig.seed_channel(&replacement).await?;
        let runtime = fixture.rig.activation.runtime();
        runtime.activate(&replacement).await?;
        let active = runtime
            .active_channel(&replacement.name)
            .context("replacement connection")?;
        assert_eq!(active.config.id, replacement.id);
        Ok(())
    })
    .await?;
    assert_eq!(
        decoded, 0,
        "retired connection cannot decode an approved press"
    );
    assert_eq!(fixture.settlements(), before + 4);
    assert_eq!(callback_state(fixture).await?, persisted);
    Ok(())
}

async fn race_callback<T>(
    fixture: &CallbackRig,
    press: impl Future<Output = Result<usize>>,
    change: impl Future<Output = Result<T>>,
) -> Result<(usize, T)> {
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    *fixture.policy.gate.lock().unwrap() = Some((entered.clone(), release.clone()));
    let intervening = async {
        timeout(WAIT, entered.notified())
            .await
            .context("authorization waits outside the adapter lock")?;
        let changed = change.await;
        release.notify_one();
        changed
    };
    let (press, result) = timeout(WAIT * 2, async { tokio::join!(press, intervening) }).await?;
    Ok((press?, result?))
}

#[tokio::test]
async fn telegram_transport_keeps_fixed_authority_and_redacts() -> Result<()> {
    use axum::http::Method;
    use gobby_comms::telegram_adapter::TelegramAdapter;

    let ledger = HttpLedger::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let proxy = format!("http://{}", listener.local_addr()?);
    let app = axum::Router::new()
        .fallback(telegram_loopback)
        .with_state(ledger.clone());
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let production = Arc::new(TelegramAdapter::with_api_root(
        "http://127.0.0.1:1",
        Arc::new(ConfigWriter),
    ));
    let invalid = Arc::new(TelegramAdapter::with_api_root(
        "http://127.0.0.1:1",
        Arc::new(ConfigWriter),
    ));
    let rig = Rig::new([
        invalid as Arc<dyn ChannelAdapter>,
        production as Arc<dyn ChannelAdapter>,
    ])?;
    let token = "4215:a2-synthetic-credential";
    let mut telegram = channel(CHANNEL, "telegram");
    telegram
        .config_json
        .insert("bot_token".into(), json!(token));
    telegram
        .config_json
        .insert("proxy_url".into(), json!("file:///a2-invalid-proxy"));
    let error = timeout(WAIT, rig.activation.runtime().activate(&telegram))
        .await?
        .expect_err("invalid explicit proxy refuses before a platform call");
    assert!(!format!("{error:?} {error}").contains(token));
    assert!(ledger.0.lock().unwrap().is_empty());
    telegram
        .config_json
        .insert("proxy_url".into(), json!(proxy));
    rig.seed_channel(&telegram).await?;
    timeout(WAIT, rig.activation.runtime().activate(&telegram)).await??;
    let active = rig
        .activation
        .runtime()
        .active_channel(CHANNEL)
        .context("composed Telegram adapter is active")?;
    assert_eq!(active.config.id, telegram.id);
    {
        let calls = ledger.0.lock().unwrap();
        assert!(
            calls
                .iter()
                .any(|(method, name, _)| *method == Method::POST && name == "getMe")
        );
        assert!(
            calls
                .iter()
                .any(|(method, name, _)| *method == Method::POST && name == "setMyCommands")
        );
    }
    let port = rig.activation.question_comms();
    assert!(
        port.is_some(),
        "A2.5: composed Telegram transport receives native question sends"
    );
    let port = port.expect("published question port");
    port.send_message(CHANNEL, PROMPT, None, metadata(CHAT))
        .await?;
    let (error, logs) =
        capture_logs(port.send_message(CHANNEL, "fixture-redirect", None, metadata(CHAT))).await;
    let error = error.expect_err("redirect refuses the send");
    for sentinel in [token, PROMPT, "fixture-redirect", CHAT] {
        assert!(!format!("{error:?} {error}").contains(sentinel));
        assert!(!logs.contains(sentinel));
    }
    assert!(
        ledger
            .0
            .lock()
            .unwrap()
            .iter()
            .all(|(_, name, _)| name != "unexpected-redirect")
    );
    rig.activation.runtime().stop().await;
    server.abort();
    Ok(())
}

#[tokio::test]
async fn telegram_menu_and_replies_use_bound_session() -> Result<()> {
    let rig = Rig::new([])?;
    let telegram = channel(CHANNEL, "telegram");
    let live = Uuid::new_v4();
    let expired = Uuid::new_v4();
    let system = Uuid::new_v4();
    rig.seed_channel(&telegram).await?;
    rig.seed_session(live, 36, "active").await?;
    rig.seed_session(expired, 37, "expired").await?;
    rig.seed_session(system, 38, "active").await?;
    let connection = rig.pool.get().await?;
    connection
        .execute(
            "UPDATE sessions SET session_type = 'terminal' WHERE id IN ($1, $2)",
            &[&live, &expired],
        )
        .await?;
    drop(connection);
    rig.actions
        .controller
        .set(TelegramActionController::new(
            Arc::new(ActionHost(rig.pool.clone())),
            system,
        ))
        .expect("action controller is installed once");

    let key = (telegram.id, format!("dm:{CHAT}"));
    rig.actions
        .bindings
        .lock()
        .unwrap()
        .insert(key.clone(), live);
    let mut menu = private_message("menu", CHAT);
    menu.content = "/agent".into();
    deliver(&rig, &telegram, menu).await?;
    {
        let dispatched = rig.actions.dispatched.lock().unwrap();
        assert_eq!(dispatched[0].session_id, Some(live));
        assert_eq!(dispatched[0].metadata_json["chat_id"], CHAT);
    }
    let mut typed = private_message("ordinary", CHAT);
    typed.content = "fixture ordinary reply".into();
    deliver(&rig, &telegram, typed).await?;
    let mut registry = TelegramCallbackRegistry::new();
    let stored = rig.seed_outbound(telegram.id, "4215", CHAT).await?;
    let markup = registry.register_keyboard(
        &json!([[{"text": "Fixture reply", "value": "fixture callback reply"}]]),
        &json!(100),
        &KeyboardScope {
            chat_id: CHAT,
            session_id: Some(&live.to_string()),
            source_id: Some(&stored.to_string()),
            ..KeyboardScope::default()
        },
    )?;
    registry.bind_keyboard(&markup, "4215");
    let callback = parse_telegram_update(&json!({"update_id": 36, "callback_query": {
        "id": "fixture-ordinary-callback", "data": markup["inline_keyboard"][0][0]["callback_data"],
        "from": {"id": 4212}, "message": {"message_id": 4215, "chat": {"id": 4212, "type": "private"}}
    }}), TelegramBot::default(), &mut registry).context("bound ordinary callback parses")?;
    deliver(&rig, &telegram, callback).await?;
    rig.actions.bindings.lock().unwrap().remove(&key);
    deliver(&rig, &telegram, private_message("unknown", CHAT)).await?;
    rig.actions.bindings.lock().unwrap().insert(key, expired);
    deliver(&rig, &telegram, private_message("expired", CHAT)).await?;

    let connection = rig.pool.get().await?;
    let deliveries = connection.query(
        "SELECT to_session, content, metadata_json FROM inter_session_messages WHERE from_session = $1 ORDER BY content",
        &[&system],
    ).await?;
    assert_eq!(
        deliveries.len(),
        2,
        "A2.6: each admitted live reply writes exactly one mailbox row"
    );
    for (row, content) in deliveries
        .iter()
        .zip(["fixture callback reply", "fixture ordinary reply"])
    {
        assert_eq!(row.get::<_, Uuid>(0), live);
        assert_eq!(row.get::<_, String>(1), content);
        assert_eq!(row.get::<_, Value>(2)["telegram_chat_id"], CHAT);
    }

    let message = Uuid::new_v4();
    connection.execute(
        "INSERT INTO comms_messages (id, channel_id, direction, content, status, metadata_json) \
         VALUES ($1, $2, 'inbound', 'terminal fixture', 'received', '{\"operator_pending\":true}')",
        &[&message, &telegram.id],
    ).await?;
    drop(connection);
    let claim = OperatorQuestionClaim::Terminal {
        message_id: message,
        channel_id: telegram.id,
        chat_id: CHAT.into(),
        thread_id: None,
        session_id: live,
        feedback: OperatorQuestionFeedback::AlreadyResolved,
    };
    let (first, second) = tokio::join!(
        gobby_comms::store::claim_operator_question(&rig.pool, &claim),
        gobby_comms::store::claim_operator_question(&rig.pool, &claim),
    );
    assert_ne!(
        first?, second?,
        "exactly one terminal disposition claimant wins"
    );
    let connection = rig.pool.get().await?;
    assert_eq!(
        connection
            .query_one(
                "SELECT count(*) FROM inter_session_messages WHERE from_session = $1",
                &[&system]
            )
            .await?
            .get::<_, i64>(0),
        2
    );
    Ok(())
}
