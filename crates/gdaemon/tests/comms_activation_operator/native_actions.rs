//! The owner that answers its own actions: the operator's waiting messages reach the saved,
//! resumed or replacing session's mailbox once, and its seat is woken.

use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use chrono::Utc;
use gobby_agents::messaging::{Message, WakeDispatcher, WakeOutcome};
use gobby_chat::ws_heartbeat::ChatRuntime;
use gobby_comms::model::ChannelConfig;
use gobby_comms::store;
use gobby_comms::telegram_adapter::TelegramAdapter;
use gobby_comms::telegram_fallback::NO_ELIGIBLE_RUNNING_NOTICE;
use gobby_core::domain_error::DomainError;
use gobby_core::hub_identity::system_session_id;
use gobby_core::route_family::BoxFut;
use gobby_core::write_fence::WriteFence;
use gobby_daemon::comms_activation::OperatorIoInputs;
use gobby_sessions::events::{StatusEffects, StatusTransition};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::{CHAT, Rig, TelegramLoopback, WAIT, sink_failure, telegram_channel};

const CONVERSATION: &str = "dm:4200";
const OFFLINE: &str = "The agent for this chat is offline.";

/// The terminal edge: records each committed row it was asked to wake a seat for.
#[derive(Default)]
struct Wakes(Mutex<Vec<(Uuid, Uuid)>>);

impl Wakes {
    fn take(&self) -> Vec<(Uuid, Uuid)> {
        std::mem::take(&mut *self.0.lock().unwrap())
    }
}

impl WakeDispatcher for Wakes {
    fn dispatch<'a>(
        &'a self,
        messages: &'a [Message],
    ) -> BoxFut<'a, Result<Vec<WakeOutcome>, DomainError>> {
        Box::pin(async move {
            let mut wakes = self.0.lock().unwrap();
            Ok(messages
                .iter()
                .map(|message| {
                    wakes.push((message.id, message.to_session));
                    WakeOutcome {
                        message_id: message.id,
                        session_id: message.to_session,
                        delivered: true,
                        details: json!({"method": "fixture"}),
                    }
                })
                .collect())
        })
    }
}

/// How a daemon's lease ends while it still has work.
#[derive(Clone, Copy, Debug)]
pub(super) enum Loss {
    /// The next lease already raised the epoch.
    Replaced,
    /// The pool's binding was revoked.
    Revoked,
    /// Only the fence is marked: the epoch is still its own and the pool still bound to it.
    Marked,
}

impl Loss {
    pub(super) const ALL: [Self; 3] = [Self::Replaced, Self::Revoked, Self::Marked];
}

pub(super) struct Native {
    pub(super) rig: Rig,
    pub(super) loopback: TelegramLoopback,
    wakes: Arc<Wakes>,
    pub(super) project: Uuid,
    identity: Uuid,
}

impl Native {
    pub(super) async fn new() -> Result<Self> {
        Self::configured(Map::new()).await
    }

    /// With `config` added to the rig's active values.
    pub(super) async fn configured(config: Map<String, Value>) -> Result<Self> {
        Self::with_chat(config, None).await
    }

    /// With `chat_backend` behind its comms sessions.
    pub(super) async fn with_chat(
        config: Map<String, Value>,
        chat_backend: Option<Arc<ChatRuntime>>,
    ) -> Result<Self> {
        Self::with_chat_adapters(config, chat_backend, []).await
    }

    pub(super) async fn with_chat_adapters(
        config: Map<String, Value>,
        chat_backend: Option<Arc<ChatRuntime>>,
        adapters: impl IntoIterator<Item = Arc<dyn gobby_comms::adapter::ChannelAdapter>>,
    ) -> Result<Self> {
        let inputs = OperatorIoInputs {
            chat_backend,
            ..Default::default()
        };
        Self::with_inputs(config, inputs, adapters).await
    }

    /// With `inputs`, over the rig's own Telegram.
    pub(super) async fn with_inputs(
        mut config: Map<String, Value>,
        inputs: OperatorIoInputs,
        adapters: impl IntoIterator<Item = Arc<dyn gobby_comms::adapter::ChannelAdapter>>,
    ) -> Result<Self> {
        let loopback = TelegramLoopback::new().await?;
        config.extend(loopback.config());
        let root = loopback.root.clone();
        let wakes = Arc::new(Wakes::default());
        let rig = Rig::composed(
            adapters,
            config,
            OperatorIoInputs {
                telegram_adapter: Some(Arc::new(move |writer| {
                    TelegramAdapter::with_api_root(&root, writer)
                })),
                ..inputs
            },
            Some(wakes.clone()),
        )
        .await?;
        let project = rig.project().await?;
        Ok(Self {
            rig,
            loopback,
            wakes,
            project,
            identity: Uuid::new_v4(),
        })
    }

    pub(super) async fn seat(&self, status: &str) -> Result<Uuid> {
        self.rig.session(self.project, status, "codex", None).await
    }

    /// A live seat whose definition allows automatic attachment.
    async fn eligible_seat(&self) -> Result<Uuid> {
        let seat = self.seat("active").await?;
        let name = "native-successor-fixture";
        let body = json!({
            "capabilities": ["auto_attach_operator_conversations"],
            "surfaces": [],
            "workflows": {"rule_selectors": {}}
        });
        let client = self.rig.pool.get().await?;
        client
            .execute(
                "INSERT INTO agent_definitions \
                   (id, name, project_id, enabled, definition_json, source) \
                 VALUES ($1, $2, $3, true, $4, 'custom')",
                &[&Uuid::new_v4(), &name, &self.project, &body],
            )
            .await?;
        client
            .execute(
                "INSERT INTO session_variables (session_id, variables) VALUES ($1, $2)",
                &[&seat, &json!({"_agent_type": name})],
            )
            .await?;
        Ok(seat)
    }

    /// An enrolled operator channel whose saved target is `holder`.
    pub(super) async fn saved_channel(&self, name: &str, holder: Uuid) -> Result<ChannelConfig> {
        self.saved_targets(name, json!({CONVERSATION: holder}))
            .await
    }

    pub(super) async fn saved_targets(&self, name: &str, targets: Value) -> Result<ChannelConfig> {
        let mut channel = telegram_channel(name, self.project);
        channel
            .config_json
            .insert("telegram_agent_targets".into(), targets);
        self.rig.seed_channel(&channel).await?;
        self.rig
            .pool
            .get()
            .await?
            .execute(
                "INSERT INTO comms_identities (id, channel_id, external_user_id, metadata_json) \
                 VALUES ($1, $2, $3, $4)",
                &[
                    &self.identity,
                    &channel.id,
                    &CHAT,
                    &json!({"telegram_dm_conversation_id": CHAT}),
                ],
            )
            .await?;
        Ok(channel)
    }

    /// A stored message of the operator that waits for the attached session.
    async fn waiting(&self, channel: &ChannelConfig, text: &str) -> Result<Uuid> {
        let id = Uuid::new_v4();
        self.rig
            .pool
            .get()
            .await?
            .execute(
                "INSERT INTO comms_messages \
                   (id, channel_id, identity_id, direction, content, content_type, \
                    platform_message_id, status, metadata_json, created_at) \
                 VALUES ($1, $2, $3, 'inbound', $4, 'text', $4, 'received', $5, \
                         clock_timestamp())",
                &[
                    &id,
                    &channel.id,
                    &self.identity,
                    &text,
                    &json!({
                        "operator_pending": true,
                        "chat_id": CHAT,
                        "conversation_id": CONVERSATION,
                        "conversation_type": "private",
                        "platform_destination": CHAT,
                    }),
                ],
            )
            .await?;
        Ok(id)
    }

    /// Gives the daemon the deployment's lease at `epoch`; what still runs under another is stale.
    pub(super) async fn lease(&self, epoch: i64) -> Result<()> {
        const DEPLOYMENT: &str = "native-operator-fixture";
        self.rig
            .pool
            .get()
            .await?
            .execute(
                "INSERT INTO deployment_runtime \
                   (deployment_token, fencing_epoch, grant_signing_secret) \
                 VALUES ($1, $2, 'synthetic') \
                 ON CONFLICT (deployment_token) DO UPDATE SET fencing_epoch = $2",
                &[&DEPLOYMENT, &epoch],
            )
            .await?;
        self.rig
            .pool
            .rebind_fence(WriteFence::new(DEPLOYMENT, epoch));
        Ok(())
    }

    /// What `work` gives when it was admitted under lease 1 and that lease then ended by `loss`.
    pub(super) async fn after_losing<T>(
        &self,
        loss: Loss,
        work: impl Future<Output = T>,
    ) -> Result<T> {
        let pool = &self.rig.pool;
        let admitted = pool.capture_fence();
        match loss {
            Loss::Replaced => self.lease(2).await?,
            Loss::Revoked => {
                pool.revoke_fence();
                return Ok(work.await);
            }
            Loss::Marked => admitted.write_fence_for(pool)?.mark_lost(),
        }
        Ok(admitted.scope(work).await)
    }

    pub(super) async fn start(&self, channel: &ChannelConfig) -> Result<()> {
        self.rig
            .activation
            .operator_io()
            .context("operator owner")?
            .start_channel(channel)
            .await
            .map_err(sink_failure)
    }

    pub(super) async fn empty_poll(&self, channel: &ChannelConfig) -> Result<()> {
        self.rig
            .activation
            .sink()
            .idle_verified(&channel.name, channel.id)
            .await
            .map_err(sink_failure)
    }

    /// Hands the listener the committed transition of `session` to `status`.
    fn transition(&self, session: Uuid, status: &str) {
        (self.rig.activation.status_listener())(StatusEffects {
            session_id: session,
            project_id: self.project,
            event: "",
            transition: Some(StatusTransition {
                session_id: session,
                project_id: self.project,
                agent_run_id: None,
                status: status.into(),
                transitioned_at: Utc::now(),
                seq_num: None,
                source: "codex".into(),
                session_ref: None,
                pulse_fence: None,
            }),
        });
    }

    pub(super) async fn target(&self, channel: &ChannelConfig) -> Result<Value> {
        Ok(self.rig.config(channel).await?["telegram_agent_targets"][CONVERSATION].clone())
    }

    /// Mailbox rows as (id, sender, recipient, content, operator mark), oldest first.
    pub(super) async fn mailbox(&self) -> Result<Vec<(Uuid, Uuid, Uuid, String, bool)>> {
        Ok(self
            .rig
            .pool
            .get()
            .await?
            .query(
                "SELECT id, from_session, to_session, content, \
                        coalesce(metadata_json @> '{\"operator_comms\": true}', false) \
                 FROM inter_session_messages ORDER BY sent_at",
                &[],
            )
            .await?
            .iter()
            .map(|row| (row.get(0), row.get(1), row.get(2), row.get(3), row.get(4)))
            .collect())
    }

    fn delivered(&self, id: Uuid, to: Uuid, text: &str) -> (Uuid, Uuid, Uuid, String, bool) {
        let sender = system_session_id(self.rig.machine);
        (id, sender, to, text.into(), true)
    }

    /// How many chat messages containing `text` Telegram received.
    pub(super) fn sent(&self, text: &str) -> usize {
        self.loopback
            .calls("sendMessage")
            .iter()
            .filter(|body| {
                body["text"]
                    .as_str()
                    .is_some_and(|sent| sent.contains(text))
            })
            .count()
    }
}

/// Polls `done` until it holds, for work a listener does in the background.
pub(super) async fn eventually(what: &str, done: impl AsyncFn() -> Result<bool>) -> Result<()> {
    tokio::time::timeout(WAIT, async {
        while !done().await? {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        Ok(())
    })
    .await
    .with_context(|| format!("timed out: {what}"))?
}

#[tokio::test]
async fn a_saved_offline_target_gets_its_messages_after_the_resume() -> Result<()> {
    let native = Native::new().await?;
    let holder = native.seat("expired").await?;
    let bystander = native.eligible_seat().await?;
    let channel = native.saved_channel("native-resume", holder).await?;
    let first = native.waiting(&channel, "first").await?;
    let second = native.waiting(&channel, "second").await?;

    native.start(&channel).await?;
    for _ in 0..3 {
        native.empty_poll(&channel).await?;
    }
    assert_eq!(native.target(&channel).await?, json!(holder));
    assert!(native.mailbox().await?.is_empty());
    assert_eq!(native.rig.pending(&channel).await?, [first, second]);
    assert_eq!(native.sent(OFFLINE), 1, "one notice per offline period");

    native.rig.set_status(holder, "active").await?;
    native.transition(holder, "active");
    eventually("the resumed session gets its messages", async || {
        Ok(native.rig.pending(&channel).await?.is_empty())
    })
    .await?;
    native.empty_poll(&channel).await?;
    assert_eq!(
        native.mailbox().await?,
        [
            native.delivered(first, holder, "first"),
            native.delivered(second, holder, "second"),
        ]
    );
    assert_eq!(native.wakes.take(), [(first, holder), (second, holder)]);
    assert_eq!(native.sent(OFFLINE), 1);
    assert_ne!(native.target(&channel).await?, json!(bystander));
    native.rig.activation.runtime().stop().await;
    Ok(())
}

#[tokio::test]
async fn a_gone_target_moves_only_to_an_eligible_seat() -> Result<()> {
    // At the start, from an ended row; while running, from a row that no longer exists.
    for deleted in [false, true] {
        let native = Native::new().await?;
        let holder = native
            .seat(if deleted { "active" } else { "closed" })
            .await?;
        let channel = native.saved_channel("native-gone", holder).await?;
        let successor = native.eligible_seat().await?;
        // Newer than the successor, so it is offered first.
        let refused = native.seat("active").await?;
        if deleted {
            native.start(&channel).await?;
        }
        if deleted {
            native
                .rig
                .pool
                .get()
                .await?
                .execute("DELETE FROM sessions WHERE id = $1", &[&holder])
                .await?;
        }
        // Stored once the holder is gone, so a background poll cannot hand it the message.
        let waiting = native.waiting(&channel, "for whoever is next").await?;
        if deleted {
            native.transition(holder, "deleted");
        } else {
            native.start(&channel).await?;
        }
        eventually("the replacing session gets the message", async || {
            Ok(native.rig.pending(&channel).await?.is_empty())
        })
        .await?;
        assert_eq!(native.target(&channel).await?, json!(successor));
        assert_ne!(successor, refused);
        assert_eq!(
            native.mailbox().await?,
            [native.delivered(waiting, successor, "for whoever is next")]
        );
        assert_eq!(native.wakes.take(), [(waiting, successor)]);
        native.rig.activation.runtime().stop().await;
    }
    Ok(())
}

/// The saved holder was deleted while the daemon was down, so no transition ever names it.
#[tokio::test]
async fn a_restored_target_without_a_session_moves_to_an_eligible_seat() -> Result<()> {
    let native = Native::new().await?;
    let successor = native.eligible_seat().await?;
    let channel = native
        .saved_channel("native-restore", Uuid::new_v4())
        .await?;
    let waiting = native.waiting(&channel, "sent while down").await?;
    native.start(&channel).await?;
    assert_eq!(native.target(&channel).await?, json!(successor));
    assert_eq!(
        native.mailbox().await?,
        [native.delivered(waiting, successor, "sent while down")]
    );
    assert_eq!(native.wakes.take(), [(waiting, successor)]);
    assert!(native.rig.pending(&channel).await?.is_empty());
    native.rig.activation.runtime().stop().await;
    Ok(())
}

/// The listener drains before its fallback, as Python does: the drain clears the operator's own
/// chat without a word, and only the topic, which no drain or poll reconciles, gets the notice.
#[tokio::test]
async fn a_deleted_target_with_no_eligible_seat_is_cleared_with_the_notice() -> Result<()> {
    const TOPIC: &str = "topic:4200:7";
    let native = Native::new().await?;
    let holder = native.seat("active").await?;
    native.seat("active").await?;
    let targets = json!({CONVERSATION: holder, TOPIC: holder});
    let channel = native
        .saved_targets("native-clear", targets.clone())
        .await?;
    native.start(&channel).await?;
    assert_eq!(
        native.rig.config(&channel).await?["telegram_agent_targets"],
        targets
    );
    native
        .rig
        .pool
        .get()
        .await?
        .execute("DELETE FROM sessions WHERE id = $1", &[&holder])
        .await?;
    native.transition(holder, "deleted");
    eventually(
        "both targets are cleared and the notice is sent",
        async || {
            let targets = native.rig.config(&channel).await?["telegram_agent_targets"].clone();
            Ok(targets == json!({}) && native.sent(NO_ELIGIBLE_RUNNING_NOTICE) > 0)
        },
    )
    .await?;
    native.rig.activation.runtime().stop().await;
    let notices: Vec<_> = native
        .loopback
        .calls("sendMessage")
        .into_iter()
        .map(|body| (body["chat_id"].clone(), body["message_thread_id"].clone()))
        .collect();
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert_eq!(notices[0].1, json!(7));
    Ok(())
}

/// The daemon lost its lease and won it back while a transition waited in the listener's queue.
/// Both holders have only a topic target, which no poll reconciles, and the queue keeps their
/// order: once the second is settled, the first has had its turn.
#[tokio::test]
async fn a_transition_from_a_lost_lease_writes_nothing_after_the_lease_returns() -> Result<()> {
    let native = Native::new().await?;
    let stale = native.seat("active").await?;
    let current = native.seat("active").await?;
    let channel = native
        .saved_targets(
            "native-fence",
            json!({"topic:4200:7": stale, "topic:4200:8": current}),
        )
        .await?;
    native.start(&channel).await?;
    native.lease(1).await?;
    let client = native.rig.pool.get().await?;
    client
        .execute(
            "DELETE FROM sessions WHERE id = ANY($1)",
            &[&vec![stale, current]],
        )
        .await?;
    drop(client);

    // The first transition's drain waits here until the lease has changed hands.
    let held = native
        .rig
        .activation
        .inbound()
        .binding_lock(channel.id)
        .await;
    native.transition(stale, "deleted");
    native.lease(2).await?;
    drop(held);
    native.transition(current, "deleted");

    eventually("the current transition is settled", async || {
        let targets = native.rig.config(&channel).await?["telegram_agent_targets"].clone();
        Ok(targets["topic:4200:8"].is_null() && native.sent(NO_ELIGIBLE_RUNNING_NOTICE) > 0)
    })
    .await?;
    native.rig.activation.runtime().stop().await;
    assert_eq!(
        native.rig.config(&channel).await?["telegram_agent_targets"],
        json!({"topic:4200:7": stale}),
        "the stale transition cleared its target"
    );
    let notices = native.loopback.calls("sendMessage");
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert_eq!(notices[0]["message_thread_id"], json!(8));
    assert!(native.mailbox().await?.is_empty());
    assert!(native.wakes.take().is_empty());
    Ok(())
}

/// A waiting row reaches the attached session whoever sent it, but only the enrolled operator's
/// own row may replace what the seat's composer holds.
#[tokio::test]
async fn a_message_of_another_identity_never_gets_the_operator_mark() -> Result<()> {
    let native = Native::new().await?;
    let holder = native.seat("active").await?;
    let channel = native.saved_channel("native-identity", holder).await?;
    let stranger = native.waiting(&channel, "from a stranger").await?;
    let unknown = native.waiting(&channel, "from nobody").await?;
    let operator = native.waiting(&channel, "from the operator").await?;
    let client = native.rig.pool.get().await?;
    let other = Uuid::new_v4();
    client
        .execute(
            "INSERT INTO comms_identities (id, channel_id, external_user_id, metadata_json) \
             VALUES ($1, $2, '4999', $3)",
            &[
                &other,
                &channel.id,
                &json!({"telegram_dm_conversation_id": CHAT}),
            ],
        )
        .await?;
    for (message, identity) in [(stranger, Some(other)), (unknown, None)] {
        client
            .execute(
                "UPDATE comms_messages SET identity_id = $2 WHERE id = $1",
                &[&message, &identity],
            )
            .await?;
    }
    drop(client);

    native.start(&channel).await?;
    let mut expected = [
        native.delivered(stranger, holder, "from a stranger"),
        native.delivered(unknown, holder, "from nobody"),
        native.delivered(operator, holder, "from the operator"),
    ];
    expected[0].4 = false;
    expected[1].4 = false;
    assert_eq!(native.mailbox().await?, expected);
    native.rig.activation.runtime().stop().await;
    Ok(())
}

/// A stop after the mailbox commit: the row is stored and may still owe its wake.
#[tokio::test]
async fn an_interrupted_delivery_is_settled_once_and_keeps_its_wake() -> Result<()> {
    for consumed in [false, true] {
        let native = Native::new().await?;
        let first = native.seat("active").await?;
        let chosen_since = native.seat("active").await?;
        let channel = native
            .saved_channel("native-interrupted", chosen_since)
            .await?;
        let message = native.waiting(&channel, "already committed").await?;
        native
            .rig
            .pool
            .get()
            .await?
            .execute(
                "INSERT INTO inter_session_messages \
                   (id, from_session, to_session, content, priority, sent_at, message_type, \
                    metadata_json, delivered_at) \
                 VALUES ($1, $2, $2, 'already committed', 'normal', now(), 'telegram_message', \
                         '{\"wake_requested\": true}', CASE WHEN $3 THEN now() END)",
                &[&message, &first, &consumed],
            )
            .await?;

        native.start(&channel).await?;
        native.empty_poll(&channel).await?;
        assert_eq!(native.mailbox().await?.len(), 1, "consumed: {consumed}");
        assert!(native.rig.pending(&channel).await?.is_empty());
        let row = store::get_message(&native.rig.pool, message)
            .await?
            .context("the operator's message remains")?;
        assert_eq!(row.session_id, Some(first), "the first recipient keeps it");
        let owed: &[(Uuid, Uuid)] = if consumed { &[] } else { &[(message, first)] };
        assert_eq!(native.wakes.take(), owed, "consumed: {consumed}");
        native.rig.activation.runtime().stop().await;
    }
    Ok(())
}

/// The replied-to message names no pending question, so the reply is an ordinary message.
#[tokio::test]
async fn a_reply_to_a_question_reaches_the_session_as_a_message() -> Result<()> {
    let native = Native::new().await?;
    let holder = native.seat("active").await?;
    let channel = native.saved_channel("native-question", holder).await?;
    let answer = native.waiting(&channel, "option one").await?;
    let client = native.rig.pool.get().await?;
    client
        .execute(
            "INSERT INTO comms_messages \
               (id, channel_id, direction, content, content_type, platform_message_id, \
                session_id, status, metadata_json) \
             VALUES ($1, $2, 'outbound', 'Which option?', 'text', '4801', $3, 'sent', $4)",
            &[
                &Uuid::new_v4(),
                &channel.id,
                &holder,
                &json!({"platform_destination": CHAT, "pending_question": true}),
            ],
        )
        .await?;
    client
        .execute(
            "UPDATE comms_messages \
             SET metadata_json = metadata_json || '{\"reply_to_message_id\": \"4801\"}' \
             WHERE id = $1",
            &[&answer],
        )
        .await?;
    drop(client);
    native.start(&channel).await?;
    assert_eq!(
        native.mailbox().await?,
        [native.delivered(answer, holder, "option one")]
    );
    assert!(native.rig.pending(&channel).await?.is_empty());
    native.rig.activation.runtime().stop().await;
    Ok(())
}
