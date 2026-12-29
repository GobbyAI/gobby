//! Who may press the button of an agent's decision. Python checks the chat but never the presser.
//!
//! Every sender whose id the channel's `allow_from` names answers any decision, also one whose asker
//! is gone. `*` and a group's own list name nobody. Any other admitted sender answers only the
//! decision of their own comms session, in their private chat.

use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use gobby_chat::ws_heartbeat::ChatRuntime;
use gobby_comms::adapter::{ChannelAdapter, InboundDelivery};
use gobby_comms::model::ChannelConfig;
use gobby_comms::runtime::ActiveChannels;
use gobby_core::hub_identity::{system_session_external_id, system_session_id};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::agent_menu::keyboard;
use super::native_actions::{Loss, Native};
use super::questions::{
    Button, PERSONAL, approval, configure, poll, sent_button, session_after, shared_channel,
    stored_session,
};
use super::{
    TraceBuffer, WAIT, deliver_telegram_update, fixture_schema_change, outbound, telegram_channel,
};

const OPERATOR: i64 = 4200;
const MEMBER: i64 = 4999;
const GROUP: i64 = -1_004_200;
const TOPIC: Option<i64> = Some(7);

/// A rig with a chat that creates sessions for ordinary senders and answers nothing.
pub(super) async fn chatting() -> Result<Native> {
    chatting_with(Arc::default()).await
}

/// [`chatting`] with `chat` behind the comms sessions. The daemon's start creates the system
/// session, which sends each answer.
pub(super) async fn chatting_with(chat: Arc<ChatRuntime>) -> Result<Native> {
    chatting_with_adapters(chat, []).await
}

pub(super) async fn chatting_with_adapters(
    chat: Arc<ChatRuntime>,
    adapters: impl IntoIterator<Item = Arc<dyn ChannelAdapter>>,
) -> Result<Native> {
    let create = Map::from_iter([("communications.auto_create_sessions".into(), json!(true))]);
    let native = Native::with_chat_adapters(create, Some(chat), adapters).await?;
    let machine = native.rig.machine;
    let client = native.rig.pool.get().await?;
    client
        .execute(
            "INSERT INTO projects (id, name) VALUES ($1, '_personal') ON CONFLICT DO NOTHING",
            &[&PERSONAL],
        )
        .await?;
    client
        .execute(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status) \
             VALUES ($1, $2, $3, 'system', $4, 'active')",
            &[
                &system_session_id(machine),
                &system_session_external_id(machine),
                &machine,
                &PERSONAL,
            ],
        )
        .await?;
    drop(client);
    Ok(native)
}

/// The operator's channel, whose group also admits the member.
async fn group_channel(native: &Native, name: &str) -> Result<ChannelConfig> {
    let mut channel = telegram_channel(name, native.project);
    let group = json!({"allow_from": ["4200", "4999"], "require_mention": false});
    let groups = json!({GROUP.to_string(): group});
    channel.config_json.insert("groups".into(), groups);
    native.rig.seed_channel(&channel).await?;
    native.start(&channel).await?;
    Ok(channel)
}

/// All that a press can change: the channel's stored messages, the mailbox, and Telegram's chat.
async fn state(native: &Native, channel: &ChannelConfig) -> Result<(Vec<String>, [usize; 4])> {
    let client = native.rig.pool.get().await?;
    let rows = client
        .query(
            "SELECT m::text FROM comms_messages AS m WHERE channel_id = $1 ORDER BY id",
            &[&channel.id],
        )
        .await?;
    drop(client);
    let calls = [
        native.mailbox().await?.len(),
        native.sends().len(),
        native.edits().len(),
        native.loopback.calls("editMessageReplyMarkup").len(),
    ];
    Ok((rows.iter().map(|row| row.get(0)).collect(), calls))
}

/// Delivers a press that must change nothing, and returns what was logged meanwhile.
async fn refused(native: &Native, channel: &ChannelConfig, update: &Value) -> Result<String> {
    let before = state(native, channel).await?;
    let log = Arc::new(Mutex::new(Vec::new()));
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::INFO)
        .with_writer(move || TraceBuffer(writer.clone()))
        .finish();
    let capture = tracing::subscriber::set_default(subscriber);
    let delivered = deliver_telegram_update(&native.rig, channel, update).await;
    drop(capture);
    delivered?;
    assert_eq!(state(native, channel).await?, before, "{update}");
    let log = String::from_utf8(log.lock().unwrap().clone())?;
    // The channel's own ID is random and could hold a sender's digits.
    Ok(log.replace(&channel.id.to_string(), "CHANNEL"))
}

/// Each refusal left one line that names the channel, and neither the presser, the token nor
/// the decision's text.
fn logged_once(refusals: &[(&Value, String)]) {
    for (update, log) in refusals {
        let lines = log.lines().filter(|line| line.contains("refused"));
        assert_eq!(lines.count(), 1, "one refusal line: {log:?}");
        assert!(log.contains("CHANNEL"), "{log}");
        let query = &update["callback_query"];
        let token = query["data"].as_str().unwrap_or_default();
        let from = query["from"]["id"].to_string();
        // The fixture's own press ID, which a line may name, holds the presser's digits.
        let rest = log.replace(query["id"].as_str().unwrap_or_default(), "PRESS");
        for private in [token, &from, "Deploy it?", "marguerite", "Marguerite"] {
            assert!(!rest.contains(private), "{private}: {log}");
        }
    }
}

/// The decision `source` has exactly one answer, by `sender`, which its asker was sent once.
async fn answered_once(
    native: &Native,
    channel: &ChannelConfig,
    (source, asker): (Uuid, Uuid),
    sender: i64,
    delivery: &str,
) -> Result<()> {
    let client = native.rig.pool.get().await?;
    let answers = client
        .query(
            "SELECT id, content, metadata_json FROM comms_messages \
             WHERE channel_id = $1 AND content_type = 'callback'",
            &[&channel.id],
        )
        .await?;
    assert_eq!(answers.len(), 1, "one stored answer");
    let answer: Uuid = answers[0].get(0);
    assert_eq!(answers[0].get::<_, String>(1), "approve");
    let metadata: Value = answers[0].get(2);
    assert_eq!(metadata["external_user_id"], json!(sender.to_string()));
    assert_eq!(metadata["callback_decision_id"], json!(source));
    assert_eq!(metadata["answer_delivery"], json!(delivery));
    drop(client);
    let decision = metadata_of(native, source).await?;
    assert_eq!(decision["callback_state"], json!("answered"));
    assert_eq!(decision["callback_answer_id"], json!(answer));

    let mailbox = native.mailbox().await?;
    assert_eq!(mailbox.len(), 1, "{mailbox:?}");
    let (id, from, to, content, _) = &mailbox[0];
    let system = system_session_id(native.rig.machine);
    assert_eq!((*id, *from, *to), (answer, system, asker));
    let expected = format!("Telegram decision {source} was answered: approve");
    assert_eq!(content, &expected);
    Ok(())
}

async fn metadata_of(native: &Native, message: Uuid) -> Result<Value> {
    let client = native.rig.pool.get().await?;
    let row = client
        .query_one(
            "SELECT metadata_json FROM comms_messages WHERE id = $1",
            &[&message],
        )
        .await?;
    Ok(row.get(0))
}

/// Adds `values` to a stored message's metadata.
async fn patch(native: &Native, message: Uuid, values: Value) -> Result<()> {
    let client = native.rig.pool.get().await?;
    let patched = client
        .execute(
            "UPDATE comms_messages SET metadata_json = metadata_json || $2 WHERE id = $1",
            &[&message, &values],
        )
        .await?;
    assert_eq!(patched, 1);
    Ok(())
}

#[tokio::test]
async fn a_registered_senders_presses_leave_the_decision_to_the_operator() -> Result<()> {
    let native = chatting().await?;
    let mut channel = shared_channel(&native, "press-private").await?;
    let session = stored_session(&native, &channel, 901).await?;
    configure(&native, &mut channel, json!({"allow_from": ["4200"]})).await?;
    let holder = native.seat("active").await?;
    assert_ne!(session, holder);
    let (source, approve) = approval(&native, &channel, holder, OPERATOR, None).await?;

    let stranger = approve.pressed(&native, MEMBER, OPERATOR, None)?;
    let first = refused(&native, &channel, &stranger).await?;
    let second = refused(&native, &channel, &stranger).await?;

    let press = approve.pressed(&native, OPERATOR, OPERATOR, None)?;
    deliver_telegram_update(&native.rig, &channel, &press).await?;
    let asked = (source, holder);
    answered_once(&native, &channel, asked, OPERATOR, "mailbox").await?;
    deliver_telegram_update(&native.rig, &channel, &press).await?;
    answered_once(&native, &channel, asked, OPERATOR, "mailbox").await?;
    logged_once(&[(&stranger, first), (&stranger, second)]);
    native.rig.activation.runtime().stop().await;
    Ok(())
}

#[tokio::test]
async fn a_topic_member_approves_nothing_and_the_operator_does() -> Result<()> {
    let native = chatting().await?;
    let channel = group_channel(&native, "press-topic").await?;
    let holder = native.seat("active").await?;
    let (source, approve) = approval(&native, &channel, holder, GROUP, TOPIC).await?;

    let member = approve.pressed(&native, MEMBER, GROUP, TOPIC)?;
    let log = refused(&native, &channel, &member).await?;

    let press = approve.pressed(&native, OPERATOR, GROUP, TOPIC)?;
    deliver_telegram_update(&native.rig, &channel, &press).await?;
    answered_once(&native, &channel, (source, holder), OPERATOR, "mailbox").await?;
    logged_once(&[(&member, log)]);
    native.rig.activation.runtime().stop().await;
    Ok(())
}

/// The channel admits everyone and names no sender; a sender still answers their own session.
#[tokio::test]
async fn a_comms_sessions_decision_is_answered_by_its_own_sender() -> Result<()> {
    let native = chatting().await?;
    let mut channel = shared_channel(&native, "press-own").await?;
    let session = stored_session(&native, &channel, 901).await?;
    // `*` admits both senders and names neither.
    configure(&native, &mut channel, json!({"allow_from": ["*"]})).await?;

    // The same session's decision, shown in the other sender's chat.
    let (_, elsewhere) = approval(&native, &channel, session, OPERATOR, None).await?;
    let other = elsewhere.pressed(&native, OPERATOR, OPERATOR, None)?;
    let log = refused(&native, &channel, &other).await?;

    let (source, approve) = approval(&native, &channel, session, MEMBER, None).await?;
    let press = approve.pressed(&native, MEMBER, MEMBER, None)?;
    deliver_telegram_update(&native.rig, &channel, &press).await?;
    answered_once(&native, &channel, (source, session), MEMBER, "responder").await?;
    logged_once(&[(&other, log)]);
    native.rig.activation.runtime().stop().await;
    Ok(())
}

/// Deleting the asker unlinks its decision; a named sender's answer is stored and told to nobody.
#[tokio::test]
async fn a_decision_whose_asker_is_gone_is_answered_without_a_delivery() -> Result<()> {
    let native = chatting().await?;
    let channel = group_channel(&native, "press-gone").await?;
    let holder = native.seat("active").await?;
    let (source, approve) = approval(&native, &channel, holder, GROUP, TOPIC).await?;
    let client = native.rig.pool.get().await?;
    client
        .execute("DELETE FROM sessions WHERE id = $1", &[&holder])
        .await?;
    drop(client);
    let member = approve.pressed(&native, MEMBER, GROUP, TOPIC)?;
    let log = refused(&native, &channel, &member).await?;
    logged_once(&[(&member, log)]);

    for press in ["first press", "second press"] {
        let update = approve.pressed(&native, OPERATOR, GROUP, TOPIC)?;
        deliver_telegram_update(&native.rig, &channel, &update).await?;
        let client = native.rig.pool.get().await?;
        let answers = client
            .query(
                "SELECT content, metadata_json FROM comms_messages \
                 WHERE channel_id = $1 AND content_type = 'callback'",
                &[&channel.id],
            )
            .await?;
        drop(client);
        assert_eq!(answers.len(), 1, "{press}: one stored answer");
        assert_eq!(answers[0].get::<_, String>(0), "approve", "{press}");
        let metadata: Value = answers[0].get(1);
        assert_eq!(metadata["external_user_id"], json!(OPERATOR.to_string()));
        assert_eq!(metadata["callback_decision_id"], json!(source));
        assert_eq!(metadata.get("answer_delivery"), None, "{press}");
        let decision = metadata_of(&native, source).await?;
        assert_eq!(decision["callback_state"], json!("answered"), "{press}");
        assert_eq!(decision.get("callback_answer_id"), None, "{press}");
        assert_eq!(native.mailbox().await?.len(), 0, "{press}: nobody to tell");
    }
    native.rig.activation.runtime().stop().await;
    Ok(())
}

/// Every sender the channel names may answer, each in a chat that admits them.
#[tokio::test]
async fn each_named_sender_answers_a_terminals_decision() -> Result<()> {
    for presser in [OPERATOR, MEMBER] {
        let native = chatting().await?;
        let mut channel = group_channel(&native, "press-named").await?;
        let named = json!({"allow_from": ["4200", "4999"]});
        configure(&native, &mut channel, named).await?;
        let holder = native.seat("active").await?;
        let (source, approve) = approval(&native, &channel, holder, GROUP, TOPIC).await?;
        let press = approve.pressed(&native, presser, GROUP, TOPIC)?;
        deliver_telegram_update(&native.rig, &channel, &press).await?;
        answered_once(&native, &channel, (source, holder), presser, "mailbox")
            .await
            .with_context(|| presser.to_string())?;
        native.rig.activation.runtime().stop().await;
    }
    Ok(())
}

/// The right to answer comes from the sender list alone.
#[tokio::test]
async fn a_named_sender_answers_without_an_operator_project() -> Result<()> {
    let native = chatting().await?;
    let mut channel = telegram_channel("press-no-project", native.project);
    channel.config_json.remove("operator_project_id");
    native.rig.seed_channel(&channel).await?;
    native.start(&channel).await?;
    let holder = native.seat("active").await?;
    let (source, approve) = approval(&native, &channel, holder, OPERATOR, None).await?;
    let press = approve.pressed(&native, OPERATOR, OPERATOR, None)?;
    deliver_telegram_update(&native.rig, &channel, &press).await?;
    answered_once(&native, &channel, (source, holder), OPERATOR, "mailbox").await?;
    native.rig.activation.runtime().stop().await;
    Ok(())
}

/// A sender is named by Telegram's ID alone; `*`, a username and a display name name nobody.
#[tokio::test]
async fn a_channel_that_names_no_sender_id_has_nobody_to_approve() -> Result<()> {
    for (case, senders, presser) in [
        ("anyone", json!(["*"]), OPERATOR),
        ("a username", json!(["marguerite_v"]), MEMBER),
        ("a handle", json!(["@marguerite_v"]), MEMBER),
        ("a display name", json!(["Marguerite"]), MEMBER),
    ] {
        let native = chatting().await?;
        let mut channel = group_channel(&native, "press-unnamed").await?;
        configure(&native, &mut channel, json!({"allow_from": senders})).await?;
        let holder = native.seat("active").await?;
        let (_, approve) = approval(&native, &channel, holder, GROUP, TOPIC).await?;
        let mut press = approve.pressed(&native, presser, GROUP, TOPIC)?;
        press["callback_query"]["from"]["username"] = json!("marguerite_v");
        press["callback_query"]["from"]["first_name"] = json!("Marguerite");
        let log = refused(&native, &channel, &press)
            .await
            .with_context(|| case.to_owned())?;
        logged_once(&[(&press, log)]);
        native.rig.activation.runtime().stop().await;
    }
    Ok(())
}

/// A failed answer of a comms session, and the button that retries it in the group's topic.
async fn failed_answer(native: &Native, channel: &ChannelConfig) -> Result<(Uuid, Button)> {
    let asker = native
        .rig
        .session(native.project, "active", "comms", None)
        .await?;
    let (source, _) = approval(native, channel, asker, GROUP, TOPIC).await?;
    let answer = Uuid::new_v4();
    let failed = json!({
        "answer_delivery": "responder", "answer_outcome": "failed", "answer_attempt": 1,
        "callback_decision_id": source, "chat_id": GROUP.to_string(),
        "platform_destination": GROUP.to_string(),
    });
    let mut message = outbound("Deploy it?");
    message.id = Some(source.to_string());
    message.platform_destination = GROUP.to_string();
    message.platform_thread_id = TOPIC.map(|thread| thread.to_string());
    message.session_id = Some(asker.to_string());
    message.metadata = Map::from_iter([
        (
            "inline_keyboard".into(),
            json!([[{"text": "Retry answer", "value": "1"}]]),
        ),
        ("callback_action".into(), json!("retry_answer")),
    ]);
    let retry = sent_button(native, channel, &message).await?;
    let client = native.rig.pool.get().await?;
    client
        .execute(
            "INSERT INTO comms_messages \
               (id, channel_id, direction, content, content_type, platform_message_id, \
                session_id, status, metadata_json) \
             VALUES ($1, $2, 'inbound', 'approve', 'callback', 'callback:first', $3, \
                     'received', $4)",
            &[&answer, &channel.id, &asker, &failed],
        )
        .await?;
    client
        .execute(
            "UPDATE comms_messages SET platform_message_id = $2 WHERE id = $1",
            &[&source, &retry.message.to_string()],
        )
        .await?;
    drop(client);
    let closed = json!({"callback_state": "answered", "callback_answer_id": answer});
    patch(native, source, closed).await?;
    Ok((answer, retry))
}

#[tokio::test]
async fn a_refused_retry_starts_no_attempt() -> Result<()> {
    let native = chatting().await?;
    let channel = group_channel(&native, "press-retry").await?;
    let (answer, retry) = failed_answer(&native, &channel).await?;
    let member = retry.pressed(&native, MEMBER, GROUP, TOPIC)?;
    let log = refused(&native, &channel, &member).await?;
    let press = retry.pressed(&native, OPERATOR, GROUP, TOPIC)?;
    deliver_telegram_update(&native.rig, &channel, &press).await?;
    let retried = metadata_of(&native, answer).await?;
    assert_eq!(retried["answer_attempt"], json!(2), "{retried}");
    logged_once(&[(&member, log)]);
    native.rig.activation.runtime().stop().await;
    Ok(())
}

/// A press behind the stored generation republishes the keyboard, for the operator only.
#[tokio::test]
async fn a_refused_stale_press_republishes_nothing() -> Result<()> {
    let native = chatting().await?;
    let channel = group_channel(&native, "press-stale").await?;
    let holder = native.seat("active").await?;
    let (source, approve) = approval(&native, &channel, holder, GROUP, TOPIC).await?;
    patch(&native, source, json!({"callback_generation": 1})).await?;

    let member = approve.pressed(&native, MEMBER, GROUP, TOPIC)?;
    let log = refused(&native, &channel, &member).await?;

    let stale = approve.pressed(&native, OPERATOR, GROUP, TOPIC)?;
    deliver_telegram_update(&native.rig, &channel, &stale).await?;
    let decision = metadata_of(&native, source).await?;
    assert_eq!(decision["callback_generation"], json!(2), "{decision}");
    assert!(decision["callback_state"].is_null(), "{decision}");
    let mut edits = native.edits();
    edits.extend(native.loopback.calls("editMessageReplyMarkup"));
    let shown = edits.iter().flat_map(|edit| keyboard(edit).concat()).last();
    let (_, data) = shown.context("a republished button")?;
    let fresh = Button {
        message: approve.message,
        data,
    };
    let press = fresh.pressed(&native, OPERATOR, GROUP, TOPIC)?;
    deliver_telegram_update(&native.rig, &channel, &press).await?;
    answered_once(&native, &channel, (source, holder), OPERATOR, "mailbox").await?;
    logged_once(&[(&member, log)]);
    native.rig.activation.runtime().stop().await;
    Ok(())
}

/// The channel as stored at the press decides, not as it was when the decision was sent.
#[tokio::test]
async fn a_replaced_operator_no_longer_approves() -> Result<()> {
    let native = chatting().await?;
    let mut channel = group_channel(&native, "press-replaced").await?;
    let holder = native.seat("active").await?;
    let (source, approve) = approval(&native, &channel, holder, GROUP, TOPIC).await?;
    configure(&native, &mut channel, json!({"allow_from": ["4999"]})).await?;
    let former = approve.pressed(&native, OPERATOR, GROUP, TOPIC)?;
    let log = refused(&native, &channel, &former).await?;
    let press = approve.pressed(&native, MEMBER, GROUP, TOPIC)?;
    deliver_telegram_update(&native.rig, &channel, &press).await?;
    answered_once(&native, &channel, (source, holder), MEMBER, "mailbox").await?;
    logged_once(&[(&former, log)]);
    native.rig.activation.runtime().stop().await;
    Ok(())
}

/// The operator is replaced after the press was admitted and before its answer is stored, which
/// must therefore wait for the channel's row.
#[tokio::test]
async fn an_operator_replaced_during_the_press_stores_no_answer() -> Result<()> {
    let native = chatting().await?;
    let channel = group_channel(&native, "press-raced").await?;
    let holder = native.seat("active").await?;
    let (_, approve) = approval(&native, &channel, holder, GROUP, TOPIC).await?;
    let press = approve.pressed(&native, OPERATOR, GROUP, TOPIC)?;
    let before = state(&native, &channel).await?;

    let mut locker = native.rig.pool.get().await?;
    let parent: i32 = locker
        .query_one("SELECT pg_backend_pid()", &[])
        .await?
        .get(0);
    let replacing = locker.transaction().await?;
    replacing
        .execute(
            "UPDATE comms_channels SET config_json = config_json || $2 WHERE id = $1",
            &[&channel.id, &json!({"allow_from": ["4999"]})],
        )
        .await?;
    let waits = async {
        let observer = native.rig.pool.get().await?;
        let blocked = async {
            loop {
                let row = observer
                    .query_one(
                        "SELECT EXISTS (SELECT 1 FROM pg_stat_activity \
                         WHERE datname = current_database() \
                           AND $1 = ANY(pg_blocking_pids(pid)))",
                        &[&parent],
                    )
                    .await?;
                if row.get(0) {
                    return Ok::<_, anyhow::Error>(());
                }
                tokio::task::yield_now().await;
            }
        };
        let blocked = tokio::time::timeout(WAIT, blocked).await;
        replacing.commit().await?;
        blocked.context("the press did not wait for the channel's row")?
    };
    let delivery = deliver_telegram_update(&native.rig, &channel, &press);
    let (delivered, waited) = tokio::join!(delivery, waits);
    waited?;
    delivered?;
    assert_eq!(state(&native, &channel).await?, before);
    native.rig.activation.runtime().stop().await;
    Ok(())
}

/// A presser who cannot be checked is neither refused nor accepted: the update stays unhandled.
#[tokio::test]
async fn a_failed_check_of_the_presser_is_polled_again() -> Result<()> {
    for table in ["comms_channels", "sessions"] {
        let native = chatting().await?;
        let mut channel = shared_channel(&native, "press-unread").await?;
        let (asker, presser, delivery) = if table == "sessions" {
            let session = stored_session(&native, &channel, 901).await?;
            (session, MEMBER, "responder")
        } else {
            configure(&native, &mut channel, json!({"allow_from": ["4200"]})).await?;
            (native.seat("active").await?, OPERATOR, "mailbox")
        };
        let (source, approve) = approval(&native, &channel, asker, presser, None).await?;
        let before = state(&native, &channel).await?;
        let press = [approve.pressed(&native, presser, presser, None)?];

        let away = format!("ALTER TABLE {table} RENAME TO {table}_away");
        fixture_schema_change(&native.rig, away).await?;
        let unread = poll(&native, &channel, &press).await;
        let back = format!("ALTER TABLE {table}_away RENAME TO {table}");
        fixture_schema_change(&native.rig, back).await?;
        let handled = matches!(unread, Ok((true, _)));
        assert!(!handled, "{table}: the press was acknowledged");
        assert_eq!(state(&native, &channel).await?, before, "{table}");

        let again = poll(&native, &channel, &press).await?;
        assert_eq!(again, (true, json!(0)), "{table}: the press is asked again");
        answered_once(&native, &channel, (source, asker), presser, delivery).await?;
        native.rig.activation.runtime().stop().await;
    }
    Ok(())
}

/// The lease is lost before the answer is stored. The next lease polls the press again.
#[tokio::test]
async fn a_press_under_a_lost_lease_is_answered_by_the_next() -> Result<()> {
    for loss in Loss::ALL {
        let native = chatting().await?;
        let mut channel = shared_channel(&native, "press-fence").await?;
        configure(&native, &mut channel, json!({"allow_from": ["4200"]})).await?;
        native.lease(1).await?;
        let holder = native.seat("active").await?;
        let (source, approve) = approval(&native, &channel, holder, OPERATOR, None).await?;
        let before = state(&native, &channel).await?;
        let press = [approve.pressed(&native, OPERATOR, OPERATOR, None)?];
        let polled = poll(&native, &channel, &press);
        let polled = native.after_losing(loss, polled).await?;
        let handled = matches!(polled, Ok((true, _)));
        assert!(!handled, "{loss:?}: the press was acknowledged");

        native.lease(2).await?;
        let after = state(&native, &channel).await?;
        assert_eq!(after, before, "{loss:?}");
        let again = poll(&native, &channel, &press).await?;
        assert_eq!(again, (true, json!(0)), "{loss:?}");
        answered_once(&native, &channel, (source, holder), OPERATOR, "mailbox").await?;
        native.rig.activation.runtime().stop().await;
    }
    Ok(())
}

#[tokio::test]
async fn without_a_chat_backend_even_the_operators_press_is_refused() -> Result<()> {
    let native = Native::new().await?;
    let holder = native.seat("active").await?;
    let channel = native.saved_channel("press-no-chat", holder).await?;
    native.start(&channel).await?;
    let (_, approve) = approval(&native, &channel, holder, OPERATOR, None).await?;
    let press = approve.pressed(&native, OPERATOR, OPERATOR, None)?;
    let log = refused(&native, &channel, &press).await?;
    logged_once(&[(&press, log)]);
    native.rig.activation.runtime().stop().await;
    Ok(())
}

/// The group's session belongs to the whole conversation, so even its own member approves
/// nothing there.
#[tokio::test]
async fn in_a_group_only_the_operator_answers_a_comms_session() -> Result<()> {
    let native = chatting().await?;
    let channel = group_channel(&native, "press-group").await?;
    let hello = json!({
        "update_id": 901,
        "message": {
            "message_id": 901,
            "message_thread_id": 7,
            "is_topic_message": true,
            "chat": {"id": GROUP, "type": "supergroup"},
            "from": {"id": MEMBER},
            "text": "hello",
        },
    });
    let session = session_after(&native, &channel, &hello).await?;
    let (source, approve) = approval(&native, &channel, session, GROUP, TOPIC).await?;
    let member = approve.pressed(&native, MEMBER, GROUP, TOPIC)?;
    let log = refused(&native, &channel, &member).await?;
    let press = approve.pressed(&native, OPERATOR, GROUP, TOPIC)?;
    deliver_telegram_update(&native.rig, &channel, &press).await?;
    answered_once(&native, &channel, (source, session), OPERATOR, "responder").await?;
    logged_once(&[(&member, log)]);
    native.rig.activation.runtime().stop().await;
    Ok(())
}

/// A sender answers what their own private session asked only in their private chat, even when
/// its decision is shown in a group that admits them.
#[tokio::test]
async fn a_sender_does_not_answer_their_own_session_in_a_group() -> Result<()> {
    let native = chatting().await?;
    let mut channel = shared_channel(&native, "press-shown").await?;
    let group = json!({"allow_from": ["4200", "4999"], "require_mention": false});
    let groups = json!({"groups": {GROUP.to_string(): group}});
    configure(&native, &mut channel, groups).await?;
    let session = stored_session(&native, &channel, 901).await?;
    // Only the group's own list still admits the sender, and that list names nobody.
    configure(&native, &mut channel, json!({"allow_from": ["4200"]})).await?;
    let (_, approve) = approval(&native, &channel, session, GROUP, TOPIC).await?;
    let press = approve.pressed(&native, MEMBER, GROUP, TOPIC)?;
    let log = refused(&native, &channel, &press).await?;
    logged_once(&[(&press, log)]);
    native.rig.activation.runtime().stop().await;
    Ok(())
}

#[tokio::test]
async fn two_presses_at_once_store_one_answer() -> Result<()> {
    for same in [true, false] {
        let native = chatting().await?;
        let mut channel = shared_channel(&native, "press-twice").await?;
        configure(&native, &mut channel, json!({"allow_from": ["4200"]})).await?;
        let holder = native.seat("active").await?;
        let (source, approve) = approval(&native, &channel, holder, OPERATOR, None).await?;
        let first = approve.pressed(&native, OPERATOR, OPERATOR, None)?;
        let mut second = first.clone();
        if !same {
            second["callback_query"]["id"] = json!("press-again");
        }
        let (one, two) = tokio::join!(
            deliver_telegram_update(&native.rig, &channel, &first),
            deliver_telegram_update(&native.rig, &channel, &second),
        );
        one?;
        two?;
        answered_once(&native, &channel, (source, holder), OPERATOR, "mailbox")
            .await
            .with_context(|| format!("the same delivery: {same}"))?;
        native.rig.activation.runtime().stop().await;
    }
    Ok(())
}

/// The mailbox insert is the transaction's last write, after the check and the answer.
#[tokio::test]
async fn an_answer_that_fails_to_store_is_polled_again() -> Result<()> {
    let native = chatting().await?;
    let mut channel = shared_channel(&native, "press-unstored").await?;
    configure(&native, &mut channel, json!({"allow_from": ["4200"]})).await?;
    let holder = native.seat("active").await?;
    let (source, approve) = approval(&native, &channel, holder, OPERATOR, None).await?;
    let before = state(&native, &channel).await?;
    let press = [approve.pressed(&native, OPERATOR, OPERATOR, None)?];

    let away = "ALTER TABLE inter_session_messages RENAME TO inter_session_messages_away";
    fixture_schema_change(&native.rig, away.to_owned()).await?;
    let unstored = poll(&native, &channel, &press).await;
    let back = "ALTER TABLE inter_session_messages_away RENAME TO inter_session_messages";
    fixture_schema_change(&native.rig, back.to_owned()).await?;
    let handled = matches!(unstored, Ok((true, _)));
    assert!(!handled, "the press was acknowledged");
    assert_eq!(state(&native, &channel).await?, before);

    let again = poll(&native, &channel, &press).await?;
    assert_eq!(again, (true, json!(0)), "the press is asked again");
    answered_once(&native, &channel, (source, holder), OPERATOR, "mailbox").await?;
    native.rig.activation.runtime().stop().await;
    Ok(())
}

/// A press that cannot be checked yet holds back only itself and what follows it.
#[tokio::test]
async fn an_unchecked_press_does_not_lose_the_message_before_it() -> Result<()> {
    let native = chatting().await?;
    let mut channel = shared_channel(&native, "press-batch").await?;
    configure(&native, &mut channel, json!({"allow_from": ["4200"]})).await?;
    let holder = native.seat("active").await?;
    let (source, approve) = approval(&native, &channel, holder, OPERATOR, None).await?;
    let press = approve.pressed(&native, OPERATOR, OPERATOR, None)?;
    let hello = json!({
        "update_id": 901,
        "message": {
            "message_id": 901,
            "chat": {"id": OPERATOR, "type": "private"},
            "from": {"id": OPERATOR},
            "text": "hello",
        },
    });
    let updates = [hello, press.clone()];
    let requests = &native.loopback.requests;
    requests.lock().unwrap().updates.extend(updates);
    let runtime = native.rig.activation.runtime();
    let active = runtime.active_channel(&channel.name);
    let adapter = active.context("active Telegram")?.adapter;

    let away = "ALTER TABLE comms_channels RENAME TO comms_channels_away";
    fixture_schema_change(&native.rig, away.to_owned()).await?;
    let decoded = adapter.inbound(InboundDelivery::Poll).await;
    let back = "ALTER TABLE comms_channels_away RENAME TO comms_channels";
    fixture_schema_change(&native.rig, back.to_owned()).await?;
    let decoded = decoded?;
    assert_eq!(decoded.len(), 1);
    assert_eq!(decoded[0].content, "hello");
    adapter.acknowledge(&decoded).await?;

    let again = poll(&native, &channel, &[press]).await?;
    // Only the message was acknowledged.
    assert_eq!(again, (true, json!(902)));
    answered_once(&native, &channel, (source, holder), OPERATOR, "mailbox").await?;
    native.rig.activation.runtime().stop().await;
    Ok(())
}

#[tokio::test]
async fn a_sender_no_longer_allowed_answers_not_even_their_own_session() -> Result<()> {
    let native = chatting().await?;
    let mut channel = shared_channel(&native, "press-removed").await?;
    let session = stored_session(&native, &channel, 901).await?;
    let (_, approve) = approval(&native, &channel, session, MEMBER, None).await?;
    configure(&native, &mut channel, json!({"allow_from": ["4200"]})).await?;
    let press = approve.pressed(&native, MEMBER, MEMBER, None)?;
    let log = refused(&native, &channel, &press).await?;
    logged_once(&[(&press, log)]);
    native.rig.activation.runtime().stop().await;
    Ok(())
}

/// Only a comms session is a sender's own. A stored link to a terminal session gives its sender
/// no right to that terminal's decisions.
#[tokio::test]
async fn a_sender_linked_to_a_terminal_session_does_not_approve_for_it() -> Result<()> {
    let native = chatting().await?;
    let mut channel = shared_channel(&native, "press-linked").await?;
    stored_session(&native, &channel, 901).await?;
    configure(&native, &mut channel, json!({"allow_from": ["*"]})).await?;
    let holder = native.seat("active").await?;
    let client = native.rig.pool.get().await?;
    let linked = client
        .execute(
            "UPDATE comms_identities SET session_id = $3 \
             WHERE channel_id = $1 AND external_user_id = $2",
            &[&channel.id, &MEMBER.to_string(), &holder],
        )
        .await?;
    assert_eq!(linked, 1);
    drop(client);
    let (_, approve) = approval(&native, &channel, holder, MEMBER, None).await?;
    let press = approve.pressed(&native, MEMBER, MEMBER, None)?;
    let log = refused(&native, &channel, &press).await?;
    logged_once(&[(&press, log)]);
    native.rig.activation.runtime().stop().await;
    Ok(())
}

#[tokio::test]
async fn the_operator_answers_a_comms_session_in_their_own_chat() -> Result<()> {
    let native = chatting().await?;
    let mut channel = shared_channel(&native, "press-other").await?;
    let session = stored_session(&native, &channel, 901).await?;
    configure(&native, &mut channel, json!({"allow_from": ["4200"]})).await?;
    let (source, approve) = approval(&native, &channel, session, OPERATOR, None).await?;
    let press = approve.pressed(&native, OPERATOR, OPERATOR, None)?;
    deliver_telegram_update(&native.rig, &channel, &press).await?;
    answered_once(&native, &channel, (source, session), OPERATOR, "responder").await?;
    native.rig.activation.runtime().stop().await;
    Ok(())
}
