//! A terminal session's questions in the operator's chat, and the session of an ordinary sender.
//! Python: `TelegramQuestionController` and `CommunicationsManager`'s `register_session`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use gobby_comms::adapter::{InboundDelivery, OutboundMessage};
use gobby_comms::model::ChannelConfig;
use gobby_comms::polling::InboundSink;
use gobby_comms::runtime::ActiveChannels;
use gobby_comms::telegram_questions::{
    InteractionResult, NewInteraction, PendingInteractions, QuestionError,
};
use gobby_core::postgres_pool::FenceCapture;
use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value, json};
use tokio::sync::{Notify, watch};
use tokio::task::JoinHandle;
use tokio::time::timeout;
use uuid::Uuid;

use super::agent_menu::{Keyboard, keyboard, says, typed_update};
use super::native_actions::Native;
use super::{TraceBuffer, WAIT, deliver_telegram_update, outbound, telegram_channel};

pub(super) const PERSONAL: Uuid = Uuid::from_u128(0x0006_0887);

/// One interaction in memory. Like the fenced store, it refuses a resolve from a lost lease.
#[derive(Default)]
struct Pending {
    result: watch::Sender<Option<InteractionResult>>,
    /// Whether each resolve ran under the lease that was current then.
    attempts: Mutex<Vec<bool>>,
    refuse_next: AtomicBool,
    hold_next: AtomicBool,
    waiting: Notify,
    arrived: Notify,
    release: Notify,
}

impl PendingInteractions for Pending {
    fn create<'a>(&'a self, _: NewInteraction<'a>) -> BoxFut<'a, Result<Uuid, QuestionError>> {
        Box::pin(async { Ok(Uuid::new_v4()) })
    }

    fn wait(&self, _: Uuid) -> BoxFut<'_, InteractionResult> {
        Box::pin(async {
            self.waiting.notify_one();
            let mut result = self.result.subscribe();
            let settled = result.wait_for(Option::is_some).await;
            settled.unwrap().clone().unwrap()
        })
    }

    fn resolve<'a>(
        &'a self,
        _: Uuid,
        decision: &'a str,
        response: Value,
    ) -> BoxFut<'a, Result<bool, QuestionError>> {
        Box::pin(async move {
            if self.hold_next.swap(false, Ordering::SeqCst) {
                self.arrived.notify_one();
                self.release.notified().await;
            }
            let current = FenceCapture::current().is_none_or(|lease| lease.is_current());
            self.attempts.lock().unwrap().push(current);
            if !current || self.refuse_next.swap(false, Ordering::SeqCst) {
                return Err(QuestionError::Pending("synthetic refusal".into()));
            }
            Ok(self.settle(decision, Some(response)))
        })
    }

    fn expire(&self, _: Uuid) -> BoxFut<'_, Result<(), QuestionError>> {
        Box::pin(async {
            self.settle("timeout", None);
            Ok(())
        })
    }
}

impl Pending {
    fn settle(&self, decision: &str, response: Option<Value>) -> bool {
        self.result.send_if_modified(|result| {
            let open = result.is_none();
            if open {
                *result = Some(InteractionResult {
                    decision: decision.into(),
                    response,
                });
            }
            open
        })
    }

    fn attempts(&self) -> Vec<bool> {
        self.attempts.lock().unwrap().clone()
    }
}

/// A button of a sent message.
pub(super) struct Button {
    pub(super) message: i64,
    pub(super) data: String,
}

impl Button {
    /// The update of `sender` pressing it in `chat`.
    pub(super) fn pressed(
        &self,
        native: &Native,
        sender: i64,
        chat: i64,
        thread: Option<i64>,
    ) -> Result<Value> {
        let id = 20_000 + i64::try_from(native.loopback.requests.lock().unwrap().calls.len())?;
        let kind = if chat < 0 { "supergroup" } else { "private" };
        let mut message = json!({"message_id": self.message, "chat": {"id": chat, "type": kind}});
        if let Some(thread) = thread {
            message["message_thread_id"] = json!(thread);
            message["is_topic_message"] = json!(true);
        }
        Ok(json!({
            "update_id": id,
            "callback_query": {
                "id": format!("press-{id}-{}-{sender}-{chat}", self.message),
                "from": {"id": sender},
                "message": message,
                "data": self.data,
            },
        }))
    }
}

/// Sends a message with one button, and returns that button.
pub(super) async fn sent_button(
    native: &Native,
    channel: &ChannelConfig,
    message: &OutboundMessage,
) -> Result<Button> {
    let runtime = native.rig.activation.runtime();
    let active = runtime.active_channel(&channel.name);
    let active = active.context("active Telegram")?;
    let platform = active.adapter.outbound(message).await?;
    let platform = platform.context("the message was delivered")?;
    let sent = native.sends().pop().context("a sent message")?;
    let keyboard = keyboard(&sent);
    let (_, data) = keyboard.iter().flatten().next().context("a button")?;
    Ok(Button {
        message: platform.parse()?,
        data: data.clone(),
    })
}

/// An approval that `holder` asks for in `chat`: its stored row and its button.
pub(super) async fn approval(
    native: &Native,
    channel: &ChannelConfig,
    holder: Uuid,
    chat: i64,
    thread: Option<i64>,
) -> Result<(Uuid, Button)> {
    let source = Uuid::new_v4();
    let buttons = json!([[{"text": "Approve", "value": "approve"}]]);
    let mut message = outbound("Deploy it?");
    message.id = Some(source.to_string());
    message.platform_destination = chat.to_string();
    message.platform_thread_id = thread.map(|thread| thread.to_string());
    message.session_id = Some(holder.to_string());
    message.metadata = Map::from_iter([("inline_keyboard".into(), buttons.clone())]);
    let button = sent_button(native, channel, &message).await?;
    let metadata = json!({"platform_destination": chat.to_string(), "inline_keyboard": buttons});
    let client = native.rig.pool.get().await?;
    client
        .execute(
            "INSERT INTO comms_messages \
               (id, channel_id, direction, content, content_type, platform_message_id, \
                platform_thread_id, session_id, status, metadata_json) \
             VALUES ($1, $2, 'outbound', 'Deploy it?', 'text', $3, $4, $5, 'sent', $6)",
            &[
                &source,
                &channel.id,
                &button.message.to_string(),
                &message.platform_thread_id,
                &holder,
                &metadata,
            ],
        )
        .await?;
    Ok((source, button))
}

/// Delivers `update`, a press on the approval `source`, which must change and send nothing.
async fn approval_refused(
    native: &Native,
    channel: &ChannelConfig,
    source: Uuid,
    update: &Value,
) -> Result<()> {
    let state = async || -> Result<(String, String, Value, i64)> {
        let client = native.rig.pool.get().await?;
        let row = client
            .query_one(
                "SELECT content, status, metadata_json, \
                        (SELECT count(*) FROM comms_messages \
                         WHERE channel_id = $2 AND content_type = 'callback') \
                 FROM comms_messages WHERE id = $1",
                &[&source, &channel.id],
            )
            .await?;
        Ok((row.get(0), row.get(1), row.get(2), row.get(3)))
    };
    let before = (state().await?, native.sends().len(), native.edits().len());
    deliver_telegram_update(&native.rig, channel, update).await?;
    let after = (state().await?, native.sends().len(), native.edits().len());
    assert_eq!(after, before, "{update}");
    assert!(native.mailbox().await?.is_empty(), "{update}");
    Ok(())
}

/// Adds `values` to the channel's stored and given configuration.
pub(super) async fn configure(
    native: &Native,
    channel: &mut ChannelConfig,
    values: Value,
) -> Result<()> {
    let client = native.rig.pool.get().await?;
    client
        .execute(
            "UPDATE comms_channels SET config_json = config_json || $2 WHERE id = $1",
            &[&channel.id, &values],
        )
        .await?;
    let values = values.as_object().cloned().unwrap_or_default();
    channel.config_json.extend(values);
    Ok(())
}

/// A question that waits in the operator's chat.
struct Asked {
    channel: ChannelConfig,
    pending: Arc<Pending>,
    keyboard: Keyboard,
    answer: JoinHandle<Result<Option<Value>, QuestionError>>,
}

fn input() -> Value {
    json!({"questions": [{
        "question": "Which path?",
        "header": "Path",
        "options": [{"label": "Left"}, {"label": "Right", "description": "the long way"}],
    }]})
}

impl Asked {
    async fn new(native: &Native, name: &str) -> Result<Self> {
        let holder = native.seat("active").await?;
        let channel = native.saved_channel(name, holder).await?;
        Self::on(native, channel, holder).await
    }

    async fn on(native: &Native, channel: ChannelConfig, holder: Uuid) -> Result<Self> {
        native.lease(1).await?;
        native.start(&channel).await?;
        let questions = native.rig.activation.telegram_questions();
        let questions = questions.context("the native owner's questions")?;
        let pending = Arc::new(Pending::default());
        let interactions = pending.clone();
        let answer = tokio::spawn(async move {
            questions
                .ask(interactions, holder, "call-1", &input())
                .await
        });
        timeout(WAIT, pending.waiting.notified())
            .await
            .context("the question was not asked")?;
        let sent = native.sends();
        assert_eq!(sent.len(), 1, "one question: {sent:?}");
        assert!(says(&sent[0], "Which path?"), "{}", sent[0]);
        Ok(Self {
            channel,
            pending,
            keyboard: keyboard(&sent[0]),
            answer,
        })
    }

    /// The update of `sender` pressing the button `text` of the question in `chat`.
    async fn press(&self, native: &Native, text: &str, sender: i64, chat: i64) -> Result<Value> {
        self.button(native, text)
            .await?
            .pressed(native, sender, chat, None)
    }

    async fn button(&self, native: &Native, text: &str) -> Result<Button> {
        let (_, data) = self
            .keyboard
            .iter()
            .flatten()
            .find(|(label, _)| label == text)
            .with_context(|| format!("no button {text}"))?;
        let client = native.rig.pool.get().await?;
        let row = client
            .query_one(
                "SELECT platform_message_id FROM comms_messages \
                 WHERE channel_id = $1 AND direction = 'outbound' AND status = 'sent' \
                   AND metadata_json->>'callback_action' = 'ask_user_question'",
                &[&self.channel.id],
            )
            .await?;
        Ok(Button {
            message: row.get::<_, String>(0).parse()?,
            data: data.clone(),
        })
    }

    async fn operator_press(&self, native: &Native, text: &str) -> Result<()> {
        let update = self.press(native, text, 4200, 4200).await?;
        deliver_telegram_update(&native.rig, &self.channel, &update).await
    }

    async fn choose_other(&self, native: &Native) -> Result<()> {
        self.operator_press(native, "Other").await?;
        assert_eq!(
            native.sent("Reply with your answer."),
            1,
            "{:?}",
            native.sends()
        );
        Ok(())
    }

    /// The hook output, which must carry `answer`; the buttons are gone and no seat got a message.
    async fn answered(self, native: &Native, answer: &str) -> Result<()> {
        let output = timeout(WAIT, self.answer)
            .await
            .context("the question still waits")???;
        let mut updated = input();
        updated["answers"] = json!({"Which path?": answer});
        let decision = json!({"behavior": "allow", "updatedInput": updated});
        let expected = json!({"hookSpecificOutput": {
            "hookEventName": "PermissionRequest", "decision": decision,
        }});
        assert_eq!(output, Some(expected));
        assert_eq!(native.sent("Answered."), 1, "{:?}", native.sends());
        let retired = native.edits().pop().context("the question is edited")?;
        assert!(says(&retired, "This question is resolved."), "{retired}");
        assert!(keyboard(&retired).is_empty(), "{retired}");
        let mailbox = native.mailbox().await?;
        assert!(mailbox.is_empty(), "an answer is no message");
        assert!(native.rig.pending(&self.channel).await?.is_empty());
        native.rig.activation.runtime().stop().await;
        Ok(())
    }
}

fn typed_answer(id: i64) -> Value {
    typed_update(
        &json!({"id": 4200, "type": "private"}),
        id,
        "  straight on ",
    )
}

#[tokio::test]
async fn a_pressed_option_answers_the_question() -> Result<()> {
    let native = Native::new().await?;
    let asked = Asked::new(&native, "question-press").await?;
    asked.operator_press(&native, "Right").await?;
    assert_eq!(native.sent("Answered."), 1, "{:?}", native.sends());
    asked.answered(&native, "Right").await
}

#[tokio::test]
async fn a_typed_answer_goes_to_the_question_and_never_to_the_mailbox() -> Result<()> {
    let native = Native::new().await?;
    let asked = Asked::new(&native, "question-typed").await?;
    asked.choose_other(&native).await?;
    deliver_telegram_update(&native.rig, &asked.channel, &typed_answer(901)).await?;
    asked.answered(&native, "straight on").await
}

/// Criterion 10: the row keeps its claim, and the next drain applies it once.
#[tokio::test]
async fn a_typed_answer_survives_a_failed_resolve() -> Result<()> {
    let native = Native::new().await?;
    let asked = Asked::new(&native, "question-retry").await?;
    asked.choose_other(&native).await?;
    asked.pending.refuse_next.store(true, Ordering::SeqCst);
    // The failed drain fails its batch; Telegram then delivers the update again.
    let _ = deliver_telegram_update(&native.rig, &asked.channel, &typed_answer(901)).await;
    for _ in 0..2 {
        native.empty_poll(&asked.channel).await?;
    }
    assert_eq!(asked.pending.attempts(), [true, true]);
    asked.answered(&native, "straight on").await
}

#[tokio::test]
async fn only_the_operators_own_press_in_the_questions_chat_counts() -> Result<()> {
    let native = Native::new().await?;
    let asked = Asked::new(&native, "question-stranger").await?;
    for (case, sender, chat) in [
        ("another sender", 4999, 4200),
        ("another chat", 4200, 4999),
        ("another sender's own chat", 4999, 4999),
    ] {
        let update = asked.press(&native, "Left", sender, chat).await?;
        deliver_telegram_update(&native.rig, &asked.channel, &update).await?;
        assert!(asked.pending.attempts().is_empty(), "{case}");
        assert_eq!(native.sends().len(), 1, "{case}: {:?}", native.sends());
        assert!(native.edits().is_empty(), "{case}: {:?}", native.edits());
        assert!(native.mailbox().await?.is_empty(), "{case}");
        assert!(!asked.answer.is_finished(), "{case}");
    }
    asked.operator_press(&native, "Right").await?;
    asked.answered(&native, "Right").await
}

/// The lease changes hands while the answer is being resolved. A press is then lost; a typed
/// answer keeps its claim, which the next lease applies.
#[tokio::test]
async fn an_answer_from_a_lost_lease_writes_and_sends_nothing() -> Result<()> {
    for (lost, typed) in [(false, false), (true, false), (false, true), (true, true)] {
        let case = format!("lost: {lost}, typed: {typed}");
        let native = Native::new().await?;
        let asked = Asked::new(&native, "question-fence").await?;
        let update = if typed {
            asked.choose_other(&native).await?;
            typed_answer(901)
        } else {
            asked.press(&native, "Right", 4200, 4200).await?
        };
        asked.pending.hold_next.store(true, Ordering::SeqCst);
        let handover = async {
            timeout(WAIT, asked.pending.arrived.notified())
                .await
                .with_context(|| format!("no answer was resolved, {case}"))?;
            if lost {
                native.lease(2).await?;
            }
            asked.pending.release.notify_one();
            Ok::<_, anyhow::Error>(())
        };
        let held = deliver_telegram_update(&native.rig, &asked.channel, &update);
        let (delivered, handed_over) = tokio::join!(held, handover);
        handed_over?;
        if !lost {
            delivered?;
        }
        native.empty_poll(&asked.channel).await?;
        match (lost, typed) {
            (true, false) => {
                assert_eq!(asked.pending.attempts(), [false], "{case}");
                assert_eq!(native.sent("Answered."), 0, "{case}: {:?}", native.sends());
                assert!(native.edits().is_empty(), "{case}: {:?}", native.edits());
                assert!(!asked.answer.is_finished(), "{case}");
                assert!(native.mailbox().await?.is_empty(), "{case}");
                native.rig.activation.runtime().stop().await;
            }
            (true, true) => {
                assert_eq!(asked.pending.attempts(), [false, true], "{case}");
                asked.answered(&native, "straight on").await?;
            }
            (false, _) => {
                assert_eq!(asked.pending.attempts(), [true], "{case}");
                let answer = if typed { "straight on" } else { "Right" };
                asked.answered(&native, answer).await?;
            }
        }
    }
    Ok(())
}

/// A channel with two named senders, so neither is the operator.
pub(super) async fn shared_channel(native: &Native, name: &str) -> Result<ChannelConfig> {
    let mut channel = telegram_channel(name, native.project);
    channel
        .config_json
        .insert("allow_from".into(), json!(["4200", "4999"]));
    native.rig.seed_channel(&channel).await?;
    native.start(&channel).await?;
    Ok(channel)
}

/// A rig that creates sessions for ordinary senders.
async fn registering() -> Result<Native> {
    let create = Map::from_iter([("communications.auto_create_sessions".into(), json!(true))]);
    let native = Native::configured(create).await?;
    let client = native.rig.pool.get().await?;
    client
        .execute(
            "INSERT INTO projects (id, name) VALUES ($1, '_personal') ON CONFLICT DO NOTHING",
            &[&PERSONAL],
        )
        .await?;
    drop(client);
    Ok(native)
}

/// A message in the sender's own private chat.
fn message_of(sender: i64, id: i64, text: &str) -> Value {
    json!({
        "update_id": id,
        "message": {
            "message_id": id,
            "chat": {"id": sender, "type": "private"},
            "from": {"id": sender},
            "text": text,
        },
    })
}

/// The sender's sessions, how many identities it has, and the session of each inbound message.
async fn traces(
    native: &Native,
    channel: &ChannelConfig,
    sender: i64,
) -> Result<(Vec<Uuid>, i64, Vec<Option<Uuid>>)> {
    let client = native.rig.pool.get().await?;
    let key = format!("comms:{}:{sender}", channel.id);
    let sessions = client
        .query("SELECT id FROM sessions WHERE external_id = $1", &[&key])
        .await?;
    let identities = client
        .query_one(
            "SELECT count(*) FROM comms_identities \
             WHERE channel_id = $1 AND external_user_id = $2",
            &[&channel.id, &sender.to_string()],
        )
        .await?;
    let messages = client
        .query(
            "SELECT session_id FROM comms_messages \
             WHERE channel_id = $1 AND direction = 'inbound'",
            &[&channel.id],
        )
        .await?;
    Ok((
        sessions.iter().map(|row| row.get(0)).collect(),
        identities.get(0),
        messages.iter().map(|row| row.get(0)).collect(),
    ))
}

/// Delivers a message of 4999 and returns the session its row was stored with.
pub(super) async fn stored_session(
    native: &Native,
    channel: &ChannelConfig,
    id: i64,
) -> Result<Uuid> {
    session_after(native, channel, &message_of(4999, id, "hello")).await
}

/// Delivers the message `update`, and returns the session it was linked to.
pub(super) async fn session_after(
    native: &Native,
    channel: &ChannelConfig,
    update: &Value,
) -> Result<Uuid> {
    let id = &update["message"]["message_id"];
    deliver_telegram_update(&native.rig, channel, update)
        .await
        .context("an ordinary sender's message is stored")?;
    let client = native.rig.pool.get().await?;
    let row = client
        .query_one(
            "SELECT session_id FROM comms_messages \
             WHERE channel_id = $1 AND direction = 'inbound' AND platform_message_id = $2",
            &[&channel.id, &id.to_string()],
        )
        .await?;
    row.get::<_, Option<Uuid>>(0).context("a linked session")
}

#[tokio::test]
async fn an_ordinary_sender_gets_a_session_of_their_own() -> Result<()> {
    let native = registering().await?;
    let rig = &native.rig;
    let channel = shared_channel(&native, "register-first").await?;
    let other = shared_channel(&native, "register-second").await?;
    let taken = shared_channel(&native, "register-third").await?;
    let key = format!("comms:{}:4999", channel.id);
    let taken_key = format!("comms:{}:4999", taken.id);
    let elsewhere = Uuid::new_v4();
    let client = rig.pool.get().await?;
    client
        .execute(
            "INSERT INTO machines (id, hostname, owner_user_id) VALUES ($1, $2, $3)",
            &[&elsewhere, &elsewhere.to_string(), &rig.owner],
        )
        .await?;
    // The same external id under another source, and one that another machine owns.
    let bystanders = [
        (&key, rig.machine, "codex"),
        (&taken_key, elsewhere, "comms"),
    ];
    for (key, machine, source) in bystanders {
        client
            .execute(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status) \
                 VALUES ($1, $2, $3, $4, $5, 'ended')",
                &[&Uuid::new_v4(), key, &machine, &source, &native.project],
            )
            .await?;
    }
    drop(client);

    // As in Python, registration refuses the identity another machine owns. The update is
    // consumed, because no retry can change that.
    deliver_telegram_update(rig, &taken, &message_of(4999, 900, "hello")).await?;
    let (_, identities, messages) = traces(&native, &taken, 4999).await?;
    assert_eq!((identities, messages), (0, vec![]));

    let session = stored_session(&native, &channel, 901).await?;
    assert_eq!(stored_session(&native, &channel, 902).await?, session);
    assert_ne!(stored_session(&native, &other, 903).await?, session);

    let client = rig.pool.get().await?;
    let rows = client
        .query(
            "SELECT id, machine_id, source, session_type, project_id, status, external_id \
             FROM sessions WHERE external_id = ANY($1)",
            &[&vec![key.clone(), taken_key.clone()]],
        )
        .await?;
    assert_eq!(rows.len(), 3, "one new row");
    for row in rows {
        let (id, machine): (Uuid, Uuid) = (row.get(0), row.get(1));
        let source: String = row.get(2);
        let (project, status): (Uuid, String) = (row.get(4), row.get(5));
        if id == session {
            assert_eq!((machine, source.as_str()), (rig.machine, "comms"));
            assert_eq!(row.get::<_, String>(3), "terminal");
            assert_eq!(project, PERSONAL);
            assert_eq!(status, "active");
        } else {
            let owner = row.get::<_, String>(6);
            assert!(bystanders.contains(&(&owner, machine, source.as_str())));
            assert_eq!((project, status.as_str()), (native.project, "ended"));
        }
    }
    drop(client);
    rig.activation.runtime().stop().await;
    Ok(())
}

/// Polls `updates` once as the channel's loop does: only a batch that did not fail is
/// acknowledged. Returns whether it was, and the offset the poll asked from.
pub(super) async fn poll(
    native: &Native,
    channel: &ChannelConfig,
    updates: &[Value],
) -> Result<(bool, Value)> {
    let requests = &native.loopback.requests;
    requests.lock().unwrap().updates.extend(updates.to_vec());
    let activation = &native.rig.activation;
    let selected = activation.runtime().active_channel(&channel.name);
    let adapter = selected.context("selected adapter")?.adapter;
    let messages = adapter.inbound(InboundDelivery::Poll).await?;
    let asked = native.loopback.calls("getUpdates").pop();
    let offset = asked.context("one poll")?["offset"].clone();
    let sink = activation.inbound();
    let handled = sink.handle_verified_inbound(&channel.name, channel.id, messages);
    let Ok(handled) = handled.await else {
        return Ok((false, offset));
    };
    adapter.acknowledge(&handled).await?;
    Ok((true, offset))
}

/// Gives another machine the session of sender 4999, and returns that session.
async fn owned_elsewhere(native: &Native, channel: &ChannelConfig) -> Result<Uuid> {
    let (elsewhere, owned) = (Uuid::new_v4(), Uuid::new_v4());
    let key = format!("comms:{}:4999", channel.id);
    let client = native.rig.pool.get().await?;
    client
        .execute(
            "INSERT INTO machines (id, hostname, owner_user_id) VALUES ($1, $2, $3)",
            &[&elsewhere, &elsewhere.to_string(), &native.rig.owner],
        )
        .await?;
    client
        .execute(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status) \
             VALUES ($1, $2, $3, 'comms', $4, 'ended')",
            &[&owned, &key, &elsewhere, &native.project],
        )
        .await?;
    Ok(owned)
}

/// Every session row of the hub, and how many session variables it holds.
async fn session_state(native: &Native) -> Result<(Vec<String>, i64)> {
    let client = native.rig.pool.get().await?;
    let sessions = client
        .query("SELECT s::text FROM sessions AS s ORDER BY s.id", &[])
        .await?;
    let variables = client
        .query_one("SELECT count(*) FROM session_variables", &[])
        .await?;
    Ok((
        sessions.iter().map(|row| row.get(0)).collect(),
        variables.get(0),
    ))
}

/// The first sender's identity belongs to another machine for good, so its update must not hold
/// back the next sender's, in the same batch or in the next poll.
#[tokio::test]
async fn a_sender_another_machine_owns_does_not_block_the_channel() -> Result<()> {
    for same_batch in [true, false] {
        let native = registering().await?;
        let channel = shared_channel(&native, "register-foreign").await?;
        let owned = owned_elsewhere(&native, &channel).await?;
        let before = session_state(&native).await?;
        let mut refused = message_of(4999, 900, "private words");
        refused["message"]["from"]["first_name"] = json!("Marguerite");
        refused["message"]["from"]["username"] = json!("marguerite_v");
        let next = message_of(4200, 901, "are you there");

        if same_batch {
            let first = poll(&native, &channel, &[refused, next]).await?;
            assert_eq!(first, (true, json!(0)), "the batch is acknowledged");
        } else {
            let log = Arc::new(Mutex::new(Vec::new()));
            let writer = log.clone();
            let subscriber = tracing_subscriber::fmt()
                .without_time()
                .with_ansi(false)
                .with_max_level(tracing::Level::INFO)
                .with_writer(move || TraceBuffer(writer.clone()))
                .finish();
            let capture = tracing::subscriber::set_default(subscriber);
            let first = poll(&native, &channel, &[refused]).await?;
            drop(capture);
            assert_eq!(first, (true, json!(0)), "the refused update is consumed");
            // The channel's own ID is random and could hold the sender's digits.
            let log = String::from_utf8(log.lock().unwrap().clone())?;
            let id = channel.id.to_string();
            assert!(log.contains(&id), "names the channel: {log}");
            let refusals = log.matches("communications inbound refused").count();
            assert_eq!((refusals, log.lines().count()), (1, 1), "{log}");
            let rest = log.replace(&id, "").to_lowercase();
            for private in ["4999", "marguerite", "private words"] {
                assert!(!rest.contains(private), "{private}: {log}");
            }
            let state = session_state(&native).await?;
            assert_eq!(state, before, "the refusal wrote nothing");
            let second = poll(&native, &channel, &[next]).await?;
            assert_eq!(second, (true, json!(901)), "it is not asked for again");
        }
        let last = poll(&native, &channel, &[]).await?;
        assert_eq!(last.1, json!(902), "same batch: {same_batch}");

        let (sessions, identities, messages) = traces(&native, &channel, 4999).await?;
        assert_eq!((sessions, identities), (vec![owned], 0));
        let (sessions, identities, _) = traces(&native, &channel, 4200).await?;
        assert_eq!((sessions.len(), identities), (1, 1));
        assert_eq!(messages, [Some(sessions[0])], "same batch: {same_batch}");
        let after = session_state(&native).await?;
        assert_eq!(after.0.len(), before.0.len() + 1, "only the next sender's");
        assert!(before.0.iter().all(|row| after.0.contains(row)));
        assert!(native.sends().is_empty(), "{:?}", native.sends());
        native.rig.activation.runtime().stop().await;
    }
    Ok(())
}

/// A daemon that lost its lease may not settle even a permanent refusal. The next lease polls
/// the update again and consumes it.
#[tokio::test]
async fn a_refusal_under_a_lost_lease_consumes_nothing() -> Result<()> {
    for replaced in [true, false] {
        let native = registering().await?;
        let channel = shared_channel(&native, "register-foreign-fence").await?;
        let owned = owned_elsewhere(&native, &channel).await?;
        native.lease(1).await?;
        let before = session_state(&native).await?;
        let updates = [message_of(4999, 900, "hello")];
        let polled = poll(&native, &channel, &updates);
        let polled = if replaced {
            let lost = native.rig.pool.capture_fence();
            native.lease(2).await?;
            lost.scope(polled).await?
        } else {
            native.rig.pool.revoke_fence();
            polled.await?
        };
        assert_eq!(polled, (false, json!(0)), "replaced: {replaced}");

        native.lease(2).await?;
        let state = session_state(&native).await?;
        assert_eq!(state, before, "replaced: {replaced}");
        let again = poll(&native, &channel, &updates).await?;
        assert_eq!(again, (true, json!(0)), "replaced: {replaced}");
        let last = poll(&native, &channel, &[]).await?;
        assert_eq!(last.1, json!(901), "replaced: {replaced}");
        let found = traces(&native, &channel, 4999).await?;
        assert_eq!(found, (vec![owned], 0, vec![]), "replaced: {replaced}");
        native.rig.activation.runtime().stop().await;
    }
    Ok(())
}

/// A registration that fails for a passing reason acknowledges nothing, and the next poll stores
/// each message once.
#[tokio::test]
async fn a_registration_that_can_still_succeed_is_polled_again() -> Result<()> {
    let native = registering().await?;
    let channel = shared_channel(&native, "register-later").await?;
    let client = native.rig.pool.get().await?;
    let project = "UPDATE projects SET id = $2 WHERE id = $1";
    let away = Uuid::new_v4();
    client.execute(project, &[&PERSONAL, &away]).await?;
    let updates = [
        message_of(4999, 900, "hello"),
        message_of(4200, 901, "are you there"),
    ];
    let failed = poll(&native, &channel, &updates).await?;
    assert_eq!(failed, (false, json!(0)), "nothing is acknowledged");
    let (sessions, identities, messages) = traces(&native, &channel, 4999).await?;
    assert_eq!((sessions, identities, messages), (vec![], 0, vec![]));

    client.execute(project, &[&away, &PERSONAL]).await?;
    let stored = poll(&native, &channel, &updates).await?;
    assert_eq!(stored, (true, json!(0)), "both are asked for again");
    let last = poll(&native, &channel, &[]).await?;
    assert_eq!(last.1, json!(902));
    let (sessions, identities, messages) = traces(&native, &channel, 4999).await?;
    assert_eq!((sessions.len(), identities, messages.len()), (1, 1, 2));
    native.rig.activation.runtime().stop().await;
    Ok(())
}

#[tokio::test]
async fn only_an_admitted_sender_is_registered() -> Result<()> {
    let native = registering().await?;
    let channel = shared_channel(&native, "register-stranger").await?;
    let stranger = message_of(5999, 901, "hello");
    deliver_telegram_update(&native.rig, &channel, &stranger).await?;
    let (sessions, identities, messages) = traces(&native, &channel, 5999).await?;
    assert!(sessions.is_empty(), "{sessions:?}");
    assert_eq!(identities, 0);
    assert!(messages.iter().all(Option::is_none), "{messages:?}");
    assert!(native.sends().is_empty(), "{:?}", native.sends());

    stored_session(&native, &channel, 902).await?;
    native.rig.activation.runtime().stop().await;
    Ok(())
}

#[tokio::test]
async fn two_first_messages_at_once_share_one_session() -> Result<()> {
    let native = registering().await?;
    let channel = shared_channel(&native, "register-race").await?;
    let (first, second) = (message_of(4999, 901, "one"), message_of(4999, 902, "two"));
    let (first, second) = tokio::join!(
        deliver_telegram_update(&native.rig, &channel, &first),
        deliver_telegram_update(&native.rig, &channel, &second),
    );
    first.and(second)?;
    let (sessions, identities, messages) = traces(&native, &channel, 4999).await?;
    assert_eq!((sessions.len(), identities), (1, 1));
    assert_eq!(messages, [Some(sessions[0]); 2]);
    native.rig.activation.runtime().stop().await;
    Ok(())
}

/// The lease is replaced or revoked before the write. The next lease stores the session and its
/// message once.
#[tokio::test]
async fn a_registration_from_a_lost_lease_stores_nothing() -> Result<()> {
    for replaced in [true, false] {
        let native = registering().await?;
        let channel = shared_channel(&native, "register-fence").await?;
        native.lease(1).await?;
        let update = message_of(4999, 901, "hello");
        let delivery = deliver_telegram_update(&native.rig, &channel, &update);
        let refused = if replaced {
            let lost = native.rig.pool.capture_fence();
            native.lease(2).await?;
            lost.scope(delivery).await
        } else {
            native.rig.pool.revoke_fence();
            delivery.await
        };
        assert!(refused.is_err(), "replaced: {replaced}");
        let (sessions, identities, messages) = traces(&native, &channel, 4999).await?;
        assert!(sessions.is_empty(), "replaced: {replaced}: {sessions:?}");
        assert_eq!(identities, 0, "replaced: {replaced}");
        assert!(messages.is_empty(), "replaced: {replaced}: {messages:?}");

        native.lease(2).await?;
        let session = stored_session(&native, &channel, 901).await?;
        let stored = (vec![session], 1, vec![Some(session)]);
        let found = traces(&native, &channel, 4999).await?;
        assert_eq!(found, stored, "replaced: {replaced}");
        native.rig.activation.runtime().stop().await;
    }
    Ok(())
}

/// The sender is admitted and has a session, on a channel that also carries an agent's question.
#[tokio::test]
async fn a_registered_sender_has_no_operator_rights() -> Result<()> {
    let native = registering().await?;
    let holder = native.seat("active").await?;
    let mut channel = native.saved_channel("register-rights", holder).await?;
    let senders = json!({"allow_from": ["4200", "4999"]});
    configure(&native, &mut channel, senders).await?;
    let asked = Asked::on(&native, channel, holder).await?;
    let session = stored_session(&native, &asked.channel, 901).await?;
    assert_ne!(session, holder);

    let before = native.sends().len();
    let command = message_of(4999, 902, "/agent");
    deliver_telegram_update(&native.rig, &asked.channel, &command).await?;
    let sent = native.sends().split_off(before);
    assert_eq!(sent.len(), 1, "{sent:?}");
    let refusal = "Agent controls require an authorized private chat.";
    assert!(says(&sent[0], refusal), "{}", sent[0]);
    assert!(keyboard(&sent[0]).is_empty(), "{}", sent[0]);

    for chat in [4999, 4200] {
        let update = asked.press(&native, "Left", 4999, chat).await?;
        deliver_telegram_update(&native.rig, &asked.channel, &update).await?;
        assert!(asked.pending.attempts().is_empty(), "chat {chat}");
        assert!(!asked.answer.is_finished(), "chat {chat}");
    }
    assert!(native.mailbox().await?.is_empty(), "no agent got a message");

    let before = native.sends().len();
    let questions = native.rig.activation.telegram_questions();
    let questions = questions.context("the native owner's questions")?;
    let input = input();
    let own = questions.ask(asked.pending.clone(), session, "call-2", &input);
    let own = timeout(WAIT, own).await.context("a question was asked")??;
    assert_eq!(own, None);
    assert_eq!(native.sends().len(), before, "{:?}", native.sends());

    // The native owner still refuses every approval press, the operator's own included.
    let (source, approve) = approval(&native, &asked.channel, holder, 4200, None).await?;
    for chat in [4999, 4200] {
        let update = approve.pressed(&native, 4999, chat, None)?;
        approval_refused(&native, &asked.channel, source, &update).await?;
    }
    asked.answer.abort();
    native.rig.activation.runtime().stop().await;
    Ok(())
}

/// As in Python, anyone the group's policy admits may answer in the question's topic. That
/// covers questions only, and the answer is stored with the identity of who gave it.
#[tokio::test]
async fn an_admitted_topic_member_answers_a_question_but_no_approval() -> Result<()> {
    const GROUP: i64 = -1_004_200;
    const TOPIC: Option<i64> = Some(7);
    let native = Native::new().await?;
    let holder = native.seat("active").await?;
    let targets = json!({"topic:-1004200:7": holder});
    let mut channel = native.saved_targets("question-topic", targets).await?;
    let groups = json!({"groups": {"-1004200": {"allow_from": ["4200", "4999"]}}});
    configure(&native, &mut channel, groups).await?;
    let asked = Asked::on(&native, channel, holder).await?;

    let (source, approve) = approval(&native, &asked.channel, holder, GROUP, TOPIC).await?;
    let update = approve.pressed(&native, 4999, GROUP, TOPIC)?;
    approval_refused(&native, &asked.channel, source, &update).await?;

    let right = asked.button(&native, "Right").await?;
    let stranger = right.pressed(&native, 5999, GROUP, TOPIC)?;
    deliver_telegram_update(&native.rig, &asked.channel, &stranger).await?;
    assert!(asked.pending.attempts().is_empty(), "a stranger answered");
    let update = right.pressed(&native, 4999, GROUP, TOPIC)?;
    deliver_telegram_update(&native.rig, &asked.channel, &update).await?;
    let client = native.rig.pool.get().await?;
    let senders = client
        .query(
            "SELECT identity.external_user_id FROM comms_messages AS message \
             LEFT JOIN comms_identities AS identity ON identity.id = message.identity_id \
             WHERE message.channel_id = $1 AND message.content_type = 'callback'",
            &[&asked.channel.id],
        )
        .await?;
    let senders: Vec<Option<String>> = senders.iter().map(|row| row.get(0)).collect();
    assert_eq!(senders, [Some("4999".to_owned())]);
    drop(client);
    asked.answered(&native, "Right").await
}
