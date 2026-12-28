//! Isolated hub, transport, and action fixtures for the Telegram activation suite.

use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use anyhow::{Context, Result};
use gobby_chat::turn_output::TurnStreamError;
use gobby_chat::ws_config::LiveConfig;
use gobby_chat::ws_heartbeat::ChatRuntime;
use gobby_chat::ws_turn::{
    TurnCompletion, TurnEnd, TurnHost, TurnIdentity, TurnOutput, TurnRequest, TurnSession,
};
use gobby_comms::adapter::{
    AdapterCall, AdapterError, ChannelAdapter, FetchedAttachment, InboundAttachment,
    InboundDelivery, InboundMessage, OutboundAttachment, OutboundMessage, PlatformIdentity,
    SecretLookup,
};
use gobby_comms::inbound::files::StoredInboundAttachment;
use gobby_comms::inbound::{
    AppliedQuestion, InboundCall, InboundComms, InboundIdentity, OperatorQuestionClaim,
    OperatorQuestionFeedback, OperatorTarget, QuestionRoute,
};
use gobby_comms::model::{ChannelConfig, CommsMessage, Direction};
use gobby_comms::polling::InboundSink;
use gobby_comms::runtime::{ActiveChannels, AdapterFactory};
use gobby_comms::store::StoreError;
use gobby_comms::telegram_actions::{
    ActionComms, ActionError, ActionSession, MailboxDelivery, MailboxReceipt, OperatorConversation,
    StoredAttachment, TelegramActionController,
};
use gobby_comms::telegram_adapter::{
    CallbackAdmission, CallbackCandidate, CallbackGrant, TelegramAdapter,
};
use gobby_core::admission::Caller;
use gobby_core::family::websocket::{WsFrame, WsSendRefused, WsSender};
use gobby_core::family::{ConfigEpoch, config_channel};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::BoxFut;
use gobby_daemon::comms_activation::telegram::{TelegramChatInputs, TelegramChatPolicy};
use gobby_daemon::comms_activation::{CommsActions, CommsActivation, NativeCommsInputs};
use gobby_runtime::secrets::SecretStore;
use gobby_test_support::database::RunDatabase;
use serde_json::{Map, Value, json};
use tokio::sync::Notify;
use tokio::time::timeout;
use tracing::instrument::WithSubscriber;
use uuid::Uuid;

use super::{CHAT, WAIT, callback_session_is_live};

const WEBHOOK_REFERENCE: &str = "$secret:tg_hook";
pub(super) const REVIEW_WEBHOOK_REFERENCE: &str = "$secret:tg_review";
pub(super) const REVIEW_WEBHOOK_VALUE: &str = "fixture-review-webhook-secret";

pub(super) struct Rig {
    pub(super) activation: CommsActivation,
    pub(super) actions: Arc<Actions>,
    pub(super) pool: Arc<Pool>,
    machine: Uuid,
    _home: tempfile::TempDir,
    _database: RunDatabase,
}

impl Rig {
    pub(super) fn new(adapters: impl IntoIterator<Item = Arc<dyn ChannelAdapter>>) -> Result<Self> {
        Self::with_chat(adapters, None)
    }

    pub(super) fn with_chat(
        adapters: impl IntoIterator<Item = Arc<dyn ChannelAdapter>>,
        chat: Option<TelegramChatInputs>,
    ) -> Result<Self> {
        Self::compose(adapters, chat, None)
    }

    pub(super) fn with_decision_locks(
        adapters: impl IntoIterator<Item = Arc<dyn ChannelAdapter>>,
        locks: Arc<gobby_comms::telegram_decisions::DecisionLocks>,
    ) -> Result<Self> {
        Self::compose(adapters, None, Some(locks))
    }

    fn compose(
        adapters: impl IntoIterator<Item = Arc<dyn ChannelAdapter>>,
        chat: Option<TelegramChatInputs>,
        locks: Option<Arc<gobby_comms::telegram_decisions::DecisionLocks>>,
    ) -> Result<Self> {
        let database = crate::fixture_database::ready_database().context("isolated A2 hub")?;
        let pool = Arc::new(Pool::build(
            database.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-comms-telegram-test".into(),
                acquire_timeout: WAIT,
            },
        )?);
        let home = tempfile::tempdir()?;
        let attachments = home.path().join("comms_attachments");
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&attachments)?;
        let actions = Arc::new(Actions::default());
        let machine = Uuid::new_v4();
        let (_, config) = config_channel(ConfigEpoch {
            revision: 1,
            active_values: Arc::new(Map::from_iter([
                ("communications.auto_create_sessions".into(), json!(false)),
                (
                    gobby_comms::webhook_ingress::BASE_URL_KEY.into(),
                    json!("http://127.0.0.1:1"),
                ),
            ])),
        });
        let inputs = NativeCommsInputs {
            pool: pool.clone(),
            machine_id: machine,
            actions: CommsActions::Supplied(actions.clone()),
            adapters: Arc::new(QueueFactory(Mutex::new(adapters.into_iter().collect()))),
            secrets: Arc::new(SecretStore::new(pool.clone(), home.path().to_owned())),
        };
        let activation = match (chat, locks) {
            (Some(chat), _) => {
                CommsActivation::compose_with_telegram_chat(true, home.path(), config, inputs, chat)
            }
            (None, Some(locks)) => CommsActivation::compose_with_decision_locks(
                true,
                home.path(),
                config,
                inputs,
                locks,
            ),
            (None, None) => CommsActivation::compose(true, home.path(), config, inputs),
        }
        .map_err(|error| anyhow::anyhow!("native composition failed: {error}"))?
        .context("native owner enabled for the isolated fixture")?;
        Ok(Self {
            activation,
            actions,
            pool,
            machine,
            _home: home,
            _database: database,
        })
    }

    pub(super) async fn seed_channel(&self, channel: &ChannelConfig) -> Result<()> {
        let reference = channel.webhook_secret.as_deref();
        let webhook_fixture = match reference {
            Some(WEBHOOK_REFERENCE) => Some(("tg_hook", WEBHOOK_SECRET)),
            Some(REVIEW_WEBHOOK_REFERENCE) => Some(("tg_review", REVIEW_WEBHOOK_VALUE)),
            _ => None,
        };
        if let Some((name, value)) = webhook_fixture {
            SecretStore::new(self.pool.clone(), self._home.path().to_owned())
                .set_in(name, value, "integration", None, None)
                .await?;
        }
        let connection = self.pool.get().await?;
        connection
            .execute(
                "INSERT INTO comms_channels (id, channel_type, name, enabled, config_json, webhook_secret) \
             VALUES ($1, $2, $3, $4, $5, $6)",
                &[
                    &channel.id,
                    &channel.channel_type,
                    &channel.name,
                    &channel.enabled,
                    &Value::Object(channel.config_json.clone()),
                    &channel.webhook_secret,
                ],
            )
            .await?;
        Ok(())
    }
}

struct QueueFactory(Mutex<VecDeque<Arc<dyn ChannelAdapter>>>);

impl AdapterFactory for QueueFactory {
    fn adapter(&self, _: &str) -> Option<Arc<dyn ChannelAdapter>> {
        self.0.lock().unwrap().pop_front()
    }

    fn credential_names<'a>(&self, channel: &'a ChannelConfig) -> Vec<&'a str> {
        channel
            .webhook_secret
            .as_deref()
            .and_then(|reference| reference.strip_prefix("$secret:"))
            .into_iter()
            .collect()
    }
}

pub(super) fn channel(name: &str, channel_type: &str) -> ChannelConfig {
    ChannelConfig {
        id: Uuid::new_v4(),
        name: name.into(),
        channel_type: channel_type.into(),
        enabled: true,
        config_json: Map::from_iter([("allow_from".into(), json!([CHAT]))]),
        webhook_secret: None,
    }
}

pub(super) fn envelope(id: &str, kind: &str) -> InboundMessage {
    InboundMessage {
        content: "fixture text".into(),
        content_type: kind.into(),
        platform_message_id: Some(id.into()),
        platform_thread_id: None,
        platform_destination: CHAT.into(),
        sender: Some(PlatformIdentity {
            platform_user_id: CHAT.into(),
            display_name: None,
        }),
        attachments: Vec::new(),
        metadata: Map::new(),
    }
}

#[derive(Default)]
pub(super) struct Adapter {
    pub(super) messages: Mutex<Vec<OutboundMessage>>,
    pub(super) gate: Mutex<Option<(Arc<Notify>, Arc<Notify>)>>,
    pub(super) refusal: Mutex<Option<AdapterError>>,
}

impl ChannelAdapter for Adapter {
    fn supports_webhooks(&self) -> bool {
        false
    }
    fn supports_polling(&self) -> bool {
        false
    }

    fn connect<'a>(&'a self, _: &'a ChannelConfig, _: &'a dyn SecretLookup) -> AdapterCall<'a, ()> {
        Box::pin(async { Ok(()) })
    }

    fn disconnect(&self) -> AdapterCall<'_, ()> {
        Box::pin(async { Ok(()) })
    }

    fn inbound<'a>(&'a self, _: InboundDelivery<'a>) -> AdapterCall<'a, Vec<InboundMessage>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn acknowledge<'a>(&'a self, _: &'a [InboundMessage]) -> AdapterCall<'a, ()> {
        Box::pin(async { Ok(()) })
    }

    fn outbound<'a>(&'a self, message: &'a OutboundMessage) -> AdapterCall<'a, Option<String>> {
        Box::pin(async move {
            let gate = self.gate.lock().unwrap().take();
            if let Some((entered, resume)) = gate {
                entered.notify_one();
                resume.notified().await;
            }
            self.messages.lock().unwrap().push(message.clone());
            if let Some(refusal) = self.refusal.lock().unwrap().take() {
                return Err(refusal);
            }
            Ok(Some("4101".into()))
        })
    }

    fn send_attachment<'a>(
        &'a self,
        _: &'a OutboundMessage,
        _: &'a OutboundAttachment,
        _: &'a [u8],
    ) -> AdapterCall<'a, Option<String>> {
        Box::pin(async { Err(AdapterError::Unsupported) })
    }

    fn fetch_attachment<'a>(
        &'a self,
        _: &'a InboundAttachment,
        _: &'a Path,
        _: u64,
    ) -> AdapterCall<'a, FetchedAttachment> {
        Box::pin(async { Err(AdapterError::Unsupported) })
    }
}

#[derive(Default)]
pub(super) struct Actions {
    pub(super) settlements: Mutex<Vec<CommsMessage>>,
    pub(super) dispatched: Mutex<Vec<CommsMessage>>,
    pub(super) bindings: Mutex<HashMap<(Uuid, String), Uuid>>,
    pub(super) controller: OnceLock<TelegramActionController>,
}

// The composed HubInboundStore handles storage. This fixture observes the action boundary.
impl InboundComms for Actions {
    fn channel<'a>(&'a self, _: &'a str) -> InboundCall<'a, Option<ChannelConfig>> {
        unreachable!("the composed store owns channel lookup")
    }
    fn bind_first_sender<'a>(&'a self, _: Uuid, _: &'a str) -> InboundCall<'a, ()> {
        unreachable!("the composed store owns channel policy")
    }
    fn message_by_key<'a>(
        &'a self,
        _: Uuid,
        _: &'a str,
        _: &'a str,
    ) -> InboundCall<'a, Option<CommsMessage>> {
        unreachable!("the composed store owns message lookup")
    }
    fn outbound_reply<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
        _: &'a str,
    ) -> InboundCall<'a, Option<CommsMessage>> {
        unreachable!("the composed store owns outbound lookup")
    }
    fn identity<'a>(&'a self, _: Uuid, _: &'a str) -> InboundCall<'a, Option<InboundIdentity>> {
        unreachable!("the composed store owns identity lookup")
    }
    fn upsert_identity(&self, _: InboundIdentity, _: bool) -> InboundCall<'_, Uuid> {
        unreachable!("the composed store owns identity writes")
    }
    fn session(&self, _: Uuid) -> InboundCall<'_, Option<ActionSession>> {
        unreachable!("the composed store owns session lookup")
    }
    fn register_session<'a>(&'a self, _: &'a str) -> InboundCall<'a, Uuid> {
        Box::pin(async { Err("unexpected session registration".into()) })
    }
    fn attached_session<'a>(
        &'a self,
        channel: Uuid,
        key: &'a str,
    ) -> InboundCall<'a, Option<Uuid>> {
        Box::pin(async move {
            Ok(self
                .bindings
                .lock()
                .unwrap()
                .get(&(channel, key.into()))
                .copied())
        })
    }
    fn track_thread<'a>(&'a self, _: Uuid, _: Uuid, _: &'a str) -> InboundCall<'a, ()> {
        unreachable!("the composed store owns thread tracking")
    }
    fn insert<'a>(
        &'a self,
        _: &'a CommsMessage,
        _: &'a [StoredInboundAttachment],
    ) -> BoxFut<'a, Result<Option<CommsMessage>, StoreError>> {
        unreachable!("the composed store owns message inserts")
    }
    fn settle_callback<'a>(
        &'a self,
        _: &'a ChannelConfig,
        message: &'a mut CommsMessage,
    ) -> InboundCall<'a, bool> {
        Box::pin(async move {
            self.settlements.lock().unwrap().push(message.clone());
            Ok(self.controller.get().is_some() && message.metadata_json["callback_status"] == "ok")
        })
    }
    fn accept_callback<'a>(
        &'a self,
        _: &'a ChannelConfig,
        _: &'a mut CommsMessage,
    ) -> InboundCall<'a, Option<CommsMessage>> {
        Box::pin(async { Ok(None) })
    }
    fn handle_session_action<'a>(
        &'a self,
        channel: &'a ChannelConfig,
        message: &'a CommsMessage,
    ) -> InboundCall<'a, bool> {
        Box::pin(async move {
            self.dispatched.lock().unwrap().push(message.clone());
            match self.controller.get() {
                Some(controller) => Ok(controller.handle(&channel.name, message).await?),
                None => Ok(false),
            }
        })
    }
    fn emit_message_received<'a>(&'a self, _: &'a CommsMessage) -> InboundCall<'a, ()> {
        Box::pin(async { Ok(()) })
    }
    fn operator_conversation<'a>(
        &'a self,
        _: &'a str,
    ) -> BoxFut<'a, Result<Option<OperatorConversation>, StoreError>> {
        Box::pin(async { Ok(None) })
    }
    fn reconcile_operator_target<'a>(
        &'a self,
        _: &'a ChannelConfig,
        _: &'a str,
    ) -> InboundCall<'a, OperatorTarget> {
        Box::pin(async { Ok(OperatorTarget::Nobody) })
    }

    fn claim_offline_notice<'a>(&'a self, _: Uuid, _: &'a str, _: Uuid) -> InboundCall<'a, bool> {
        unreachable!("no offline operator target")
    }
    fn recover_operator_messages(&self, _: Uuid) -> InboundCall<'_, Vec<CommsMessage>> {
        unreachable!("the composed store owns operator message lookup")
    }
    fn get_message(&self, _: Uuid) -> InboundCall<'_, Option<CommsMessage>> {
        unreachable!("the composed store owns message lookup")
    }
    fn handle_operator_action<'a>(
        &'a self,
        _: &'a ChannelConfig,
        _: &'a CommsMessage,
    ) -> InboundCall<'a, bool> {
        Box::pin(async { Ok(false) })
    }
    fn classify_operator_question<'a>(
        &'a self,
        _: &'a ChannelConfig,
        _: &'a CommsMessage,
    ) -> InboundCall<'a, QuestionRoute> {
        unreachable!("the fixture has no operator question")
    }
    fn claim_operator_question<'a>(
        &'a self,
        _: &'a OperatorQuestionClaim,
    ) -> InboundCall<'a, bool> {
        unreachable!("the composed store owns operator claims")
    }
    fn apply_operator_question<'a>(
        &'a self,
        _: &'a ChannelConfig,
        _: &'a CommsMessage,
        _: &'a OperatorQuestionClaim,
    ) -> InboundCall<'a, AppliedQuestion> {
        unreachable!("the fixture has no operator question")
    }
    fn complete_operator_message(&self, _: Uuid, _: Uuid) -> InboundCall<'_, ()> {
        unreachable!("the composed store owns operator completion")
    }
    fn operator_question_feedback<'a>(
        &'a self,
        _: &'a ChannelConfig,
        _: &'a str,
        _: Option<&'a str>,
        _: OperatorQuestionFeedback,
    ) -> BoxFut<'a, ()> {
        Box::pin(async {})
    }
}

impl Rig {
    pub(super) async fn seed_session(
        &self,
        session: Uuid,
        sequence: i32,
        status: &str,
    ) -> Result<()> {
        self.seed_session_in_project(session, sequence, status, None)
            .await
    }

    pub(super) async fn seed_session_in_project(
        &self,
        session: Uuid,
        sequence: i32,
        status: &str,
        project_name: Option<&str>,
    ) -> Result<()> {
        let connection = self.pool.get().await?;
        let owner = Uuid::new_v4();
        let project = Uuid::new_v4();
        let project_id = project.to_string();
        connection.execute(
            "INSERT INTO users (id, email, name, password_hash) VALUES ($1, $2, 'Fixture', 'x')",
            &[&owner, &format!("{owner}@fixture.test")],
        ).await?;
        connection
            .execute(
                "INSERT INTO machines (id, hostname, owner_user_id) VALUES ($1, $2, $3) \
             ON CONFLICT (id) DO NOTHING",
                &[&self.machine, &self.machine.to_string(), &owner],
            )
            .await?;
        connection
            .execute(
                "INSERT INTO projects (id, name) VALUES ($1, $2)",
                &[&project, &project_name.unwrap_or(&project_id)],
            )
            .await?;
        connection.execute(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status) \
             VALUES ($1, $2, $3, 'comms', $4, $5, $6)",
            &[&session, &session.to_string(), &self.machine, &project, &sequence, &status],
        ).await?;
        Ok(())
    }

    pub(super) async fn seed_outbound(
        &self,
        channel: Uuid,
        platform_id: &str,
        destination: &str,
    ) -> Result<Uuid> {
        let id = Uuid::new_v4();
        let connection = self.pool.get().await?;
        connection
            .execute(
                "INSERT INTO comms_messages \
             (id, channel_id, direction, content, platform_message_id, status, metadata_json) \
             VALUES ($1, $2, 'outbound', 'stored fixture', $3, 'sent', $4)",
                &[
                    &id,
                    &channel,
                    &platform_id,
                    &json!({"platform_destination": destination}),
                ],
            )
            .await?;
        Ok(id)
    }
}

#[derive(Default)]
pub(super) struct ConfigWriter;

impl gobby_comms::telegram_adapter::ChannelConfigWriter for ConfigWriter {
    fn update(&self, _: Uuid, _: Map<String, Value>) -> BoxFut<'_, Result<(), AdapterError>> {
        Box::pin(async { Ok(()) })
    }
}

pub(super) use super::review_regressions::{HttpLedger, telegram_loopback};

#[derive(Clone, Default)]
struct LogBuffer(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for LogBuffer {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

pub(super) async fn capture_logs<F: std::future::Future>(future: F) -> (F::Output, String) {
    let buffer = LogBuffer::default();
    let writer = buffer.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .without_time()
        .with_max_level(tracing::Level::DEBUG)
        .with_writer(move || writer.clone())
        .finish();
    let result = async {
        tracing::debug!("fixture debug capture");
        tracing::warn!("fixture warning capture");
        future.await
    }
    .with_subscriber(subscriber)
    .await;
    let log = String::from_utf8(buffer.0.lock().unwrap().clone()).expect("UTF-8 tracing output");
    assert!(log.contains("fixture debug capture"));
    assert!(log.contains("fixture warning capture"));
    (result, log)
}

pub(super) struct ActionHost(pub(super) Arc<Pool>);

impl ActionComms for ActionHost {
    fn channel_by_name<'a>(
        &'a self,
        name: &'a str,
    ) -> BoxFut<'a, Result<Option<ChannelConfig>, StoreError>> {
        Box::pin(gobby_comms::store::channel_by_name(&self.0, name))
    }

    fn resolve_session_reference<'a>(
        &'a self,
        _: &'a str,
        _: Option<Uuid>,
    ) -> BoxFut<'a, Result<Option<Uuid>, StoreError>> {
        Box::pin(async { Ok(None) })
    }

    fn session(&self, session: Uuid) -> BoxFut<'_, Result<Option<ActionSession>, StoreError>> {
        Box::pin(async move {
            let connection = self.0.get().await?;
            let row = connection
                .query_opt(
                    "SELECT seq_num, status, session_type FROM sessions WHERE id = $1",
                    &[&session],
                )
                .await?;
            Ok(row.map(|row| ActionSession {
                id: session,
                seq_num: row.get::<_, Option<i32>>(0).map(i64::from),
                status: row.get(1),
                terminal: row.get::<_, String>(2) == "terminal",
            }))
        })
    }

    fn mailbox_send(
        &self,
        delivery: MailboxDelivery,
    ) -> BoxFut<'_, Result<MailboxReceipt, ActionError>> {
        Box::pin(async move {
            let connection = self.0.get().await.map_err(StoreError::from)?;
            connection
                .execute(
                    "INSERT INTO inter_session_messages \
                 (id, from_session, to_session, content, sent_at, message_type, metadata_json) \
                 VALUES ($1, $2, $3, $4, now(), $5, $6)",
                    &[
                        &delivery.message_id.unwrap_or_else(Uuid::new_v4),
                        &delivery.from_session_id,
                        &delivery.target_session_id,
                        &delivery.content,
                        &delivery.message_type,
                        &Value::Object(delivery.metadata),
                    ],
                )
                .await
                .map_err(StoreError::from)?;
            Ok(MailboxReceipt {
                recipient: delivery.target_session_id,
                wake_results: Vec::new(),
            })
        })
    }

    fn wake_committed(&self, _: Uuid) -> BoxFut<'_, Result<(), ActionError>> {
        Box::pin(async { Ok(()) })
    }

    fn will_respond<'a>(&'a self, _: &'a CommsMessage) -> BoxFut<'a, bool> {
        Box::pin(async { false })
    }

    fn operator_conversation<'a>(
        &'a self,
        _: &'a str,
    ) -> BoxFut<'a, Result<Option<OperatorConversation>, StoreError>> {
        Box::pin(async { Ok(None) })
    }

    fn message_by_platform_id<'a>(
        &'a self,
        channel: &'a str,
        message: &'a str,
    ) -> BoxFut<'a, Result<Option<CommsMessage>, StoreError>> {
        Box::pin(gobby_comms::store::message_by_platform_id(
            &self.0,
            channel,
            message,
            None,
            Some(Direction::Outbound),
        ))
    }

    fn list_attachments(&self, _: Uuid) -> BoxFut<'_, Result<Vec<StoredAttachment>, StoreError>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn complete_operator_message(
        &self,
        message: Uuid,
        session: Uuid,
    ) -> BoxFut<'_, Result<(), StoreError>> {
        Box::pin(gobby_comms::store::complete_operator_message(
            &self.0, message, session,
        ))
    }

    fn send_message<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
        _: Option<Uuid>,
        _: Map<String, Value>,
    ) -> BoxFut<'a, Result<(), AdapterError>> {
        Box::pin(async { Ok(()) })
    }
}

#[derive(Default)]
pub(super) struct ChatProbe {
    pub(super) targets: HashMap<String, TurnIdentity>,
    pub(super) callers: HashMap<(Uuid, String), Caller>,
    pub(super) turns: Mutex<Vec<TurnIdentity>>,
    pub(super) resets: Mutex<Vec<TurnIdentity>>,
    pub(super) bindings: Mutex<Vec<TurnIdentity>>,
}

impl ChatProbe {
    pub(super) fn inputs(self: &Arc<Self>) -> TelegramChatInputs {
        TelegramChatInputs {
            policy: self.clone(),
            runtime: Arc::new(ChatRuntime::default().with_turn_host(self.clone())),
            output: Arc::new(ChatOutput),
        }
    }
}

impl TelegramChatPolicy for ChatProbe {
    fn caller<'a>(
        &'a self,
        channel: Uuid,
        sender: &'a str,
        _: &'a str,
    ) -> InboundCall<'a, Option<Caller>> {
        Box::pin(async move { Ok(self.callers.get(&(channel, sender.into())).cloned()) })
    }
}

impl TurnHost for ChatProbe {
    fn resolve<'a>(
        &'a self,
        conversation: &'a str,
        _: Option<&'a str>,
    ) -> BoxFut<'a, Result<Option<TurnIdentity>, String>> {
        Box::pin(async move { Ok(self.targets.get(conversation).cloned()) })
    }

    fn prepare<'a>(&'a self, request: &'a TurnRequest) -> BoxFut<'a, Result<TurnSession, String>> {
        Box::pin(async move {
            self.turns.lock().unwrap().push(request.target.clone());
            Ok(TurnSession {
                config: LiveConfig {
                    provider: Some("codex".into()),
                    ..LiveConfig::default()
                },
                message_id: "fixture-chat-message".into(),
                session_ref: "#1".into(),
                current_branch: None,
                worktree_path: None,
                plan_auto_switch: false,
                available_commands: None,
            })
        })
    }

    fn stream<'a>(
        &'a self,
        _: &'a TurnRequest,
        _: &'a mut TurnOutput<'_>,
    ) -> BoxFut<'a, Result<TurnCompletion, TurnStreamError>> {
        Box::pin(async {
            Ok(TurnCompletion {
                sdk_session_id: "fixture-chat-sdk".into(),
                tool_calls_count: 0,
                usage: None,
                context_window: None,
                duration_ms: None,
            })
        })
    }

    fn end<'a>(&'a self, target: &'a TurnIdentity, _: TurnEnd) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async move {
            self.resets.lock().unwrap().push(target.clone());
            Ok(())
        })
    }

    fn live_model(&self, target: &TurnIdentity) -> Option<String> {
        self.bindings.lock().unwrap().push(target.clone());
        Some("fixture-model".into())
    }
}

struct ChatOutput;

impl WsSender for ChatOutput {
    fn send(&self, _: WsFrame) -> BoxFut<'_, Result<(), WsSendRefused>> {
        Box::pin(async { Ok(()) })
    }

    fn close(&self, _: u16, _: String) -> BoxFut<'_, Result<(), WsSendRefused>> {
        Box::pin(async { Ok(()) })
    }
}

pub(super) const CALLBACK_CHAT: i64 = -4212;
pub(super) const CALLBACK_MESSAGE: i64 = 4215;
const WEBHOOK_SECRET: &str = "fixture-webhook-secret";

type AdmissionGate = (Arc<Notify>, Arc<Notify>);

pub(super) struct CallbackPolicy {
    channel: Uuid,
    session: Uuid,
    source: OnceLock<Uuid>,
    pool: OnceLock<Arc<Pool>>,
    pub(super) generation: AtomicU64,
    pub(super) gate: Mutex<Option<AdmissionGate>>,
}

impl CallbackAdmission for CallbackPolicy {
    fn admit<'a>(
        &'a self,
        candidate: &'a CallbackCandidate,
    ) -> BoxFut<'a, Result<Option<CallbackGrant>, StoreError>> {
        Box::pin(async move {
            if candidate.channel_id != self.channel
                || candidate.sender_id != CHAT
                || candidate.chat_id != CALLBACK_CHAT.to_string()
                || candidate.message_id != CALLBACK_MESSAGE.to_string()
                || candidate.source_id.as_ref() != self.source.get()
            {
                return Ok(None);
            }
            match candidate.action.as_deref() {
                Some("ask_user_question") if candidate.session_id == Some(self.session) => {
                    let pool = self.pool.get().expect("callback fixture pool");
                    if !callback_session_is_live(pool, self.session).await {
                        return Ok(None);
                    }
                }
                Some("agent_target")
                    if candidate.session_id.is_none() && candidate.topic_id.is_none() => {}
                _ => return Ok(None),
            }
            let generation = self.generation.load(Ordering::Acquire);
            let gate = self.gate.lock().unwrap().take();
            if let Some((entered, release)) = gate {
                entered.notify_one();
                release.notified().await;
            }
            Ok(Some(CallbackGrant(generation)))
        })
    }

    fn is_current(&self, grant: &CallbackGrant) -> bool {
        self.generation.load(Ordering::Acquire) == grant.0
    }
}

#[derive(Clone, Copy)]
pub(super) enum CallbackDelivery {
    Poll,
    Webhook,
}

pub(super) struct CallbackRig {
    pub(super) rig: Rig,
    pub(super) channel: ChannelConfig,
    pub(super) policy: Arc<CallbackPolicy>,
    pub(super) source: Uuid,
    pub(super) session: Uuid,
    adapter: Arc<dyn ChannelAdapter>,
    pub(super) ledger: HttpLedger,
    next_update: AtomicU64,
    server: tokio::task::JoinHandle<std::io::Result<()>>,
}

impl CallbackRig {
    pub(super) async fn new() -> Result<Self> {
        let mut channel = channel("a2-callback-telegram", "telegram");
        let chat = CALLBACK_CHAT.to_string();
        channel.config_json.insert(
            "groups".into(),
            json!({(&chat): {"allow_from": [CHAT, "4213"]}}),
        );
        channel
            .config_json
            .insert("bot_token".into(), json!("4215:callback-loopback"));
        channel.webhook_secret = Some(WEBHOOK_REFERENCE.into());
        let session = Uuid::new_v4();
        let policy = Arc::new(CallbackPolicy {
            channel: channel.id,
            session,
            source: OnceLock::new(),
            pool: OnceLock::new(),
            generation: AtomicU64::new(1),
            gate: Mutex::new(None),
        });
        let ledger = HttpLedger::default();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let root = format!("http://{}", listener.local_addr()?);
        let router = axum::Router::new()
            .fallback(telegram_loopback)
            .with_state(ledger.clone());
        let server = tokio::spawn(async move { axum::serve(listener, router).await });
        let adapter = Arc::new(
            TelegramAdapter::with_api_root(&root, Arc::new(ConfigWriter))
                .with_callback_admission(policy.clone()),
        );
        let rig = Rig::new([
            adapter as Arc<dyn ChannelAdapter>,
            Arc::new(Adapter::default()),
        ])?;
        assert!(policy.pool.set(rig.pool.clone()).is_ok());
        rig.seed_channel(&channel).await?;
        rig.seed_session(session, 34, "active").await?;
        let source = rig
            .seed_outbound(channel.id, &CALLBACK_MESSAGE.to_string(), &chat)
            .await?;
        policy
            .source
            .set(source)
            .expect("outbound source is seeded once");
        timeout(WAIT, rig.activation.runtime().activate(&channel)).await??;
        let active = rig
            .activation
            .runtime()
            .active_channel(&channel.name)
            .context("active callback adapter")?;
        assert_eq!(active.config.id, channel.id);
        Ok(Self {
            rig,
            channel,
            policy,
            source,
            session,
            adapter: active.adapter,
            ledger,
            next_update: AtomicU64::new(1),
            server,
        })
    }

    pub(super) async fn keyboard(
        &self,
        topic: Option<u64>,
        action: &str,
        ttl: u64,
    ) -> Result<String> {
        let message = OutboundMessage {
            content: "fixture question".into(),
            content_type: "text".into(),
            platform_destination: CALLBACK_CHAT.to_string(),
            platform_thread_id: topic.map(|value| value.to_string()),
            id: Some(self.source.to_string()),
            session_id: (action != "agent_target").then(|| self.session.to_string()),
            metadata: Map::from_iter([
                (
                    "inline_keyboard".into(),
                    json!([[{"text": "Fixture", "value": "selection"}]]),
                ),
                ("callback_ttl_seconds".into(), json!(ttl)),
                ("callback_action".into(), json!(action)),
            ]),
        };
        let sent = timeout(WAIT, self.adapter.outbound(&message)).await??;
        assert_eq!(
            sent.as_deref(),
            Some(CALLBACK_MESSAGE.to_string().as_str()),
            "loopback binds the actual platform message ID"
        );
        let ledger = self.ledger.0.lock().unwrap();
        let (_, _, body) = ledger
            .iter()
            .rev()
            .find(|(_, method, _)| method == "sendMessage")
            .context("loopback received the registered keyboard")?;
        Ok(
            body["reply_markup"]["inline_keyboard"][0][0]["callback_data"]
                .as_str()
                .context("loopback recorded a keyboard reference")?
                .to_owned(),
        )
    }

    pub(super) async fn press(
        &self,
        delivery: CallbackDelivery,
        token: &str,
        sender: i64,
        chat: i64,
        message: i64,
        topic: Option<Value>,
    ) -> Result<usize> {
        let update_id = self.next_update.fetch_add(1, Ordering::Relaxed);
        let mut source = json!({"message_id": message, "chat": {"id": chat, "type": "supergroup"}});
        if let Some(topic) = topic {
            source["message_thread_id"] = topic;
        }
        let update = json!({"update_id": update_id, "callback_query": {
            "id": format!("fixture-callback-{update_id}"), "data": token,
            "from": {"id": sender}, "message": source,
        }});
        let messages = match delivery {
            CallbackDelivery::Poll => {
                self.ledger.1.lock().unwrap().push_back(update);
                timeout(WAIT, self.adapter.inbound(InboundDelivery::Poll)).await??
            }
            CallbackDelivery::Webhook => {
                let payload = serde_json::to_vec(&update)?;
                let headers = [(
                    "x-telegram-bot-api-secret-token".into(),
                    WEBHOOK_SECRET.into(),
                )];
                timeout(
                    WAIT,
                    self.adapter.inbound(InboundDelivery::Pushed {
                        payload: &payload,
                        headers: &headers,
                    }),
                )
                .await??
            }
        };
        let decoded = messages.len();
        if decoded == 0 {
            return Ok(0);
        }
        self.rig
            .activation
            .inbound()
            .handle_verified_inbound(&self.channel.name, self.channel.id, messages)
            .await
            .map_err(|error| anyhow::anyhow!("verified callback delivery: {error}"))?;
        Ok(decoded)
    }

    pub(super) fn settlements(&self) -> usize {
        self.rig.actions.settlements.lock().unwrap().len()
    }
}

impl Drop for CallbackRig {
    fn drop(&mut self) {
        self.server.abort();
    }
}
