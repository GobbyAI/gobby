use std::collections::{HashMap, VecDeque};
use std::fs::DirBuilder;
#[cfg(unix)]
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use gobby_comms::adapter::{
    AdapterCall, AdapterError, ChannelAdapter, FetchedAttachment, InboundAttachment,
    InboundDelivery, InboundMessage, OutboundAttachment, OutboundMessage, PlatformIdentity,
    SecretLookup,
};
use gobby_comms::attachment_send::ATTACHMENT_CAP_KEY;
use gobby_comms::inbound::files::StoredInboundAttachment;
use gobby_comms::inbound::{
    AppliedQuestion, HubInboundSink, InboundCall, InboundComms, InboundIdentity,
    OperatorQuestionClaim, OperatorQuestionFeedback, OperatorTarget, QuestionRoute, Transcriber,
};
use gobby_comms::model::{ChannelConfig, CommsMessage, Direction};
use gobby_comms::runtime::{ActiveChannel, ActiveChannels};
use gobby_comms::store::StoreError;
use gobby_comms::telegram_actions::{ActionSession, OperatorConversation};
use gobby_comms::telegram_questions::TelegramQuestionController;
use gobby_core::family::{ConfigEpoch, config_channel};
use gobby_core::postgres_pool::TransactionError;
use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value, json};
use uuid::Uuid;

pub const CHANNEL: &str = "fixture";
pub const DESTINATION: &str = "-42";
pub const CAP: u64 = 16;
pub const VOICE_TIMEOUT_SECONDS: u64 = 7;
pub const OPERATOR_ERROR_MARKER: &str = "fixture-operator-source-marker";

#[derive(Debug, thiserror::Error)]
#[error("fixture operator target storage failure: {0}")]
struct OperatorTargetError(#[source] std::io::Error);

#[derive(Clone)]
pub enum Fetch {
    Bytes(Vec<u8>),
    Audio(Vec<u8>, &'static str),
    MoveStaging(PathBuf),
    WriteThenFail,
    PolicyRefused,
    #[cfg(unix)]
    Symlink(PathBuf),
    Directory,
}

#[derive(Default)]
pub struct Adapter {
    pub next_poll: Mutex<Option<Vec<InboundMessage>>>,
    pub poll_started: tokio::sync::Notify,
    pub acknowledgments: Mutex<Vec<Vec<InboundMessage>>>,
    pub fetches: Mutex<Vec<(PathBuf, u64)>>,
    pub results: Mutex<VecDeque<Fetch>>,
}

impl ChannelAdapter for Adapter {
    fn supports_webhooks(&self) -> bool {
        false
    }
    fn supports_polling(&self) -> bool {
        true
    }
    fn connect<'a>(&'a self, _: &'a ChannelConfig, _: &'a dyn SecretLookup) -> AdapterCall<'a, ()> {
        Box::pin(async { Ok(()) })
    }
    fn disconnect(&self) -> AdapterCall<'_, ()> {
        Box::pin(async { Ok(()) })
    }
    fn inbound<'a>(&'a self, _: InboundDelivery<'a>) -> AdapterCall<'a, Vec<InboundMessage>> {
        Box::pin(async {
            self.poll_started.notify_one();
            Ok(self.next_poll.lock().unwrap().take().unwrap_or_default())
        })
    }
    fn acknowledge<'a>(&'a self, messages: &'a [InboundMessage]) -> AdapterCall<'a, ()> {
        Box::pin(async {
            self.acknowledgments.lock().unwrap().push(messages.to_vec());
            Ok(())
        })
    }
    fn outbound<'a>(&'a self, _: &'a OutboundMessage) -> AdapterCall<'a, Option<String>> {
        Box::pin(async { Err(AdapterError::Unsupported) })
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
        attachment: &'a InboundAttachment,
        into: &'a Path,
        max_bytes: u64,
    ) -> AdapterCall<'a, FetchedAttachment> {
        Box::pin(async move {
            self.fetches
                .lock()
                .unwrap()
                .push((into.to_path_buf(), max_bytes));
            let outcome = self
                .results
                .lock()
                .unwrap()
                .pop_front()
                .expect("scripted attachment fetch");
            let content_type = match outcome {
                Fetch::Bytes(bytes) => {
                    std::fs::write(into, bytes).unwrap();
                    "text/plain"
                }
                Fetch::Audio(bytes, mime) => {
                    std::fs::write(into, bytes).unwrap();
                    mime
                }
                Fetch::MoveStaging(detached) => {
                    std::fs::write(into, b"fixture bytes").unwrap();
                    std::fs::rename(into.parent().unwrap(), detached).unwrap();
                    "text/plain"
                }
                Fetch::WriteThenFail => {
                    std::fs::write(into, b"partial").unwrap();
                    return Err(AdapterError::Transient("fixture write failed".into()));
                }
                Fetch::PolicyRefused => {
                    return Err(AdapterError::Platform("fixture cap refusal".into()));
                }
                #[cfg(unix)]
                Fetch::Symlink(target) => {
                    std::os::unix::fs::symlink(target, into).unwrap();
                    "text/plain"
                }
                Fetch::Directory => {
                    std::fs::create_dir(into).unwrap();
                    "text/plain"
                }
            };
            // Deliberately inaccurate length: the sink must bound its own handle read.
            Ok(FetchedAttachment {
                filename: attachment
                    .filename
                    .clone()
                    .unwrap_or_else(|| "fixture-file".into()),
                content_type: content_type.into(),
                size_bytes: 1,
                platform_path: "fixture-provider-path".into(),
            })
        })
    }
}

struct Active(ActiveChannel);

impl ActiveChannels for Active {
    fn active_channel(&self, name: &str) -> Option<ActiveChannel> {
        (name == self.0.config.name).then(|| self.0.clone())
    }

    fn active_channels(&self) -> Vec<ActiveChannel> {
        vec![self.0.clone()]
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    Bind(String),
    Register(String),
    Identity(String),
    Thread(Uuid, String),
    Settle(String),
    Accept(String),
    Insert(String),
    Action(String),
    OperatorAction { label: String, session: Uuid },
    OperatorLookup,
    Reconcile(String),
    Event(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QuestionEffect {
    Classify(Uuid),
    Claim(Uuid),
    Apply(Uuid),
    Complete(Uuid, Uuid),
    Feedback(String, Option<String>, OperatorQuestionFeedback),
}

type ClaimHook = Box<dyn FnOnce() -> BoxFut<'static, ()> + Send>;

pub enum Insert {
    Fail(String),
    Conflict(Option<Direction>),
    IndeterminateCommit { committed: bool },
}

pub struct State {
    pub channel: ChannelConfig,
    pub identities: HashMap<String, InboundIdentity>,
    pub sessions: HashMap<Uuid, ActionSession>,
    pub attachments: Vec<StoredInboundAttachment>,
    pub rows: Vec<CommsMessage>,
    pub attached: HashMap<String, Uuid>,
    pub effects: Vec<Effect>,
    pub channel_gate: Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>,
    pub bind_gate: Option<Arc<tokio::sync::Notify>>,
    pub insert: Option<Insert>,
    pub uncertain_attempt: Option<(CommsMessage, StoredInboundAttachment)>,
    pending_commit: bool,
    pub callback_allowed: bool,
    pub accept_callback: bool,
    pub consume: Option<String>,
    pub operator_target: Option<Uuid>,
    pub operator_conversation: Option<OperatorConversation>,
    pub operator_conversation_error: bool,
    pub operator_target_error: bool,
    pub pending_action_failure: Option<String>,
    pub operator_action_gate: Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>,
    pub question_effects: Vec<QuestionEffect>,
    pub question_routes: HashMap<Uuid, QuestionRoute>,
    pub question_applications: VecDeque<Result<AppliedQuestion, &'static str>>,
    pub question_completion_failures: usize,
    pub concurrent_claim: Option<OperatorQuestionClaim>,
    pub question_controller: Option<Arc<TelegramQuestionController>>,
    pub claim_hook: Option<ClaimHook>,
    /// Without a live `operator_target`, whether the holder is offline and can resume.
    pub operator_offline: bool,
    pub notice_claim_error: bool,
    /// Runs before the notice claim's write, as another process would.
    pub notice_claim_hook: Option<ClaimHook>,
    /// Holds a feedback send after it is recorded: entered, then released.
    pub feedback_gate: Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>,
}

#[derive(Clone)]
pub struct Backend(pub Arc<Mutex<State>>);

impl InboundComms for Backend {
    fn channel<'a>(&'a self, name: &'a str) -> InboundCall<'a, Option<ChannelConfig>> {
        Box::pin(async move {
            let gate = self.0.lock().unwrap().channel_gate.take();
            if let Some((entered, release)) = gate {
                entered.notify_one();
                release.notified().await;
            }
            let state = self.0.lock().unwrap();
            Ok((name == state.channel.name).then(|| state.channel.clone()))
        })
    }
    fn bind_first_sender<'a>(&'a self, _: Uuid, sender: &'a str) -> InboundCall<'a, ()> {
        Box::pin(async move {
            let gate = {
                let mut state = self.0.lock().unwrap();
                state.effects.push(Effect::Bind(sender.to_owned()));
                state.bind_gate.clone()
            };
            if let Some(gate) = gate {
                gate.notified().await;
            }
            self.0
                .lock()
                .unwrap()
                .channel
                .config_json
                .insert("allow_from".into(), json!([sender]));
            Ok(())
        })
    }
    fn message_by_key<'a>(
        &'a self,
        channel: Uuid,
        destination: &'a str,
        id: &'a str,
    ) -> InboundCall<'a, Option<CommsMessage>> {
        Box::pin(async move {
            Ok(self
                .0
                .lock()
                .unwrap()
                .rows
                .iter()
                .find(|row| {
                    row.channel_id == channel
                        && row.platform_message_id.as_deref() == Some(id)
                        && row.metadata_json["platform_destination"].as_str() == Some(destination)
                })
                .cloned())
        })
    }
    fn outbound_reply<'a>(
        &'a self,
        channel_name: &'a str,
        destination: &'a str,
        id: &'a str,
    ) -> InboundCall<'a, Option<CommsMessage>> {
        Box::pin(async move {
            let state = self.0.lock().unwrap();
            Ok(state
                .rows
                .iter()
                .find(|row| {
                    state.channel.name == channel_name
                        && row.channel_id == state.channel.id
                        && row.direction == Direction::Outbound
                        && row.metadata_json["platform_destination"].as_str() == Some(destination)
                        && (row.platform_message_id.as_deref() == Some(id)
                            || row.metadata_json["platform_message_ids"]
                                .as_array()
                                .is_some_and(|ids| {
                                    ids.iter().any(|alias| alias.as_str() == Some(id))
                                }))
                })
                .cloned())
        })
    }
    fn identity<'a>(
        &'a self,
        _: Uuid,
        sender: &'a str,
    ) -> InboundCall<'a, Option<InboundIdentity>> {
        Box::pin(async move { Ok(self.0.lock().unwrap().identities.get(sender).cloned()) })
    }
    fn upsert_identity(
        &self,
        mut identity: InboundIdentity,
        link_session: bool,
    ) -> InboundCall<'_, Uuid> {
        Box::pin(async move {
            let mut state = self.0.lock().unwrap();
            let sender = identity.identity.external_user_id.clone();
            if let Some(existing) = state.identities.get(&sender) {
                identity.identity.id = existing.identity.id;
                if !link_session {
                    identity.identity.session_id = existing.identity.session_id;
                }
                if identity.identity.external_username.is_none() {
                    identity
                        .identity
                        .external_username
                        .clone_from(&existing.identity.external_username);
                }
                let mut metadata = existing.metadata.clone();
                metadata.append(&mut identity.metadata);
                identity.metadata = metadata;
            } else if !link_session {
                identity.identity.session_id = None;
            }
            let id = identity.identity.id;
            state.effects.push(Effect::Identity(sender.clone()));
            state.identities.insert(sender, identity);
            Ok(id)
        })
    }
    fn session(&self, id: Uuid) -> InboundCall<'_, Option<ActionSession>> {
        Box::pin(async move { Ok(self.0.lock().unwrap().sessions.get(&id).cloned()) })
    }
    fn register_session<'a>(&'a self, external_id: &'a str) -> InboundCall<'a, Uuid> {
        Box::pin(async move {
            let id = Uuid::new_v4();
            let mut state = self.0.lock().unwrap();
            state.effects.push(Effect::Register(external_id.to_owned()));
            state.sessions.insert(id, session(id, "active"));
            Ok(id)
        })
    }
    fn attached_session<'a>(
        &'a self,
        _: Uuid,
        conversation: &'a str,
    ) -> InboundCall<'a, Option<Uuid>> {
        Box::pin(async move { Ok(self.0.lock().unwrap().attached.get(conversation).copied()) })
    }
    fn track_thread<'a>(&'a self, _: Uuid, session: Uuid, thread: &'a str) -> InboundCall<'a, ()> {
        Box::pin(async move {
            self.0
                .lock()
                .unwrap()
                .effects
                .push(Effect::Thread(session, thread.to_owned()));
            Ok(())
        })
    }
    fn insert<'a>(
        &'a self,
        message: &'a CommsMessage,
        attachments: &'a [StoredInboundAttachment],
    ) -> BoxFut<'a, Result<Option<CommsMessage>, StoreError>> {
        Box::pin(async move {
            tokio::task::yield_now().await;
            let mut state = self.0.lock().unwrap();
            state.effects.push(Effect::Insert(label(message)));
            if state.pending_commit {
                state.pending_commit = false;
                let (parent, attachment) = state.uncertain_attempt.clone().unwrap();
                state.rows.push(parent);
                state.attachments.push(attachment);
                return Ok(None);
            }
            match state.insert.take() {
                Some(Insert::Fail(id)) if message.platform_message_id.as_ref() == Some(&id) => {
                    return Err(StoreError::Insert);
                }
                Some(Insert::IndeterminateCommit { committed }) => {
                    state.uncertain_attempt = Some((message.clone(), attachments[0].clone()));
                    state.pending_commit = committed;
                    let cause = "invalid fixture connection config"
                        .parse::<tokio_postgres::Config>()
                        .unwrap_err();
                    return Err(StoreError::Transaction(
                        TransactionError::IndeterminateCommit(cause),
                    ));
                }
                Some(Insert::Conflict(direction)) => {
                    if let Some(direction) = direction {
                        let mut incumbent = message.clone();
                        incumbent.direction = direction;
                        incumbent.content = "durable incumbent".into();
                        state.rows.push(incumbent);
                    }
                    return Ok(None);
                }
                deferred => state.insert = deferred,
            }
            state.rows.push(message.clone());
            state.attachments.extend_from_slice(attachments);
            Ok(Some(message.clone()))
        })
    }
    fn settle_callback<'a>(
        &'a self,
        _: &'a ChannelConfig,
        message: &'a mut CommsMessage,
    ) -> InboundCall<'a, bool> {
        Box::pin(async move {
            let mut state = self.0.lock().unwrap();
            state.effects.push(Effect::Settle(label(message)));
            if state.callback_allowed {
                message.metadata_json["callback_decision_id"] = json!(Uuid::nil());
            }
            Ok(state.callback_allowed)
        })
    }
    fn accept_callback<'a>(
        &'a self,
        _: &'a ChannelConfig,
        message: &'a mut CommsMessage,
    ) -> InboundCall<'a, Option<CommsMessage>> {
        Box::pin(async move {
            let mut state = self.0.lock().unwrap();
            state.effects.push(Effect::Accept(label(message)));
            if state.accept_callback {
                state.rows.push(message.clone());
                Ok(Some(message.clone()))
            } else {
                Ok(None)
            }
        })
    }
    fn handle_session_action<'a>(
        &'a self,
        _: &'a ChannelConfig,
        message: &'a CommsMessage,
    ) -> InboundCall<'a, bool> {
        Box::pin(async move {
            let operator_pending = message.metadata_json["operator_pending"] == true;
            if operator_pending {
                let gate = self.0.lock().unwrap().operator_action_gate.take();
                if let Some((entered, release)) = gate {
                    entered.notify_one();
                    release.notified().await;
                }
            }
            let mut state = self.0.lock().unwrap();
            state.effects.push(Effect::Action(label(message)));
            if operator_pending {
                let session = message.session_id.expect("drain supplies a routed session");
                let label = label(message);
                state.effects.push(Effect::OperatorAction {
                    label: label.clone(),
                    session,
                });
                if state.pending_action_failure.as_ref() != Some(&label) {
                    let row = state
                        .rows
                        .iter_mut()
                        .find(|row| row.id == message.id)
                        .unwrap();
                    row.metadata_json
                        .as_object_mut()
                        .unwrap()
                        .remove("operator_pending");
                    row.session_id = Some(session);
                }
                return Ok(true);
            }
            Ok(
                state.consume.as_ref() == message.platform_message_id.as_ref()
                    && state.consume.is_some(),
            )
        })
    }
    fn operator_conversation<'a>(
        &'a self,
        _: &'a str,
    ) -> BoxFut<'a, Result<Option<OperatorConversation>, StoreError>> {
        Box::pin(async move {
            let mut state = self.0.lock().unwrap();
            state.effects.push(Effect::OperatorLookup);
            if state.operator_conversation_error {
                return Err(StoreError::Direction);
            }
            Ok(state.operator_conversation.clone())
        })
    }

    fn reconcile_operator_target<'a>(
        &'a self,
        _: &'a ChannelConfig,
        conversation_id: &'a str,
    ) -> InboundCall<'a, OperatorTarget> {
        Box::pin(async move {
            let mut state = self.0.lock().unwrap();
            state
                .effects
                .push(Effect::Reconcile(conversation_id.into()));
            if state.operator_target_error {
                return Err(
                    OperatorTargetError(std::io::Error::other(OPERATOR_ERROR_MARKER)).into(),
                );
            }
            Ok(match state.operator_target {
                Some(session) => OperatorTarget::Live(session),
                None if state.operator_offline => OperatorTarget::Offline,
                None => OperatorTarget::Nobody,
            })
        })
    }

    fn claim_offline_notice<'a>(
        &'a self,
        channel_id: Uuid,
        conversation_id: &'a str,
        message_id: Uuid,
    ) -> InboundCall<'a, bool> {
        Box::pin(async move {
            let hook = self.0.lock().unwrap().notice_claim_hook.take();
            if let Some(hook) = hook {
                hook().await;
            }
            let mut state = self.0.lock().unwrap();
            if state.notice_claim_error {
                return Err("fixture notice claim write failure".into());
            }
            let waits = |row: &CommsMessage| {
                row.channel_id == channel_id
                    && row.metadata_json["operator_pending"] == true
                    && row.metadata_json["chat_id"]
                        .as_str()
                        .is_some_and(|chat| format!("dm:{chat}") == conversation_id)
            };
            if state
                .rows
                .iter()
                .any(|row| waits(row) && row.metadata_json.get("offline_notice").is_some())
            {
                return Ok(false);
            }
            let Some(row) = state
                .rows
                .iter_mut()
                .find(|row| row.id == message_id && waits(row))
            else {
                return Ok(false);
            };
            row.metadata_json["offline_notice"] = json!(true);
            Ok(true)
        })
    }

    fn recover_operator_messages(&self, channel_id: Uuid) -> InboundCall<'_, Vec<CommsMessage>> {
        Box::pin(async move {
            let state = self.0.lock().unwrap();
            let mut rows: Vec<_> = state
                .rows
                .iter()
                .filter(|row| {
                    row.channel_id == channel_id
                        && row.direction == Direction::Inbound
                        && row.metadata_json["operator_pending"] == true
                })
                .cloned()
                .collect();
            rows.sort_by_key(|row| (row.created_at, row.id));
            Ok(rows)
        })
    }

    fn get_message(&self, message_id: Uuid) -> InboundCall<'_, Option<CommsMessage>> {
        Box::pin(async move {
            Ok(self
                .0
                .lock()
                .unwrap()
                .rows
                .iter()
                .find(|row| row.id == message_id)
                .cloned())
        })
    }

    fn handle_operator_action<'a>(
        &'a self,
        channel: &'a ChannelConfig,
        message: &'a CommsMessage,
    ) -> InboundCall<'a, bool> {
        self.handle_session_action(channel, message)
    }

    fn classify_operator_question<'a>(
        &'a self,
        channel: &'a ChannelConfig,
        message: &'a CommsMessage,
    ) -> InboundCall<'a, QuestionRoute> {
        Box::pin(async move {
            let controller = {
                let mut state = self.0.lock().unwrap();
                state
                    .question_effects
                    .push(QuestionEffect::Classify(message.id));
                if let Some(route) = state.question_routes.get(&message.id) {
                    return Ok(route.clone());
                }
                state.question_controller.clone()
            };
            match controller {
                Some(controller) => controller
                    .classify(channel, message)
                    .await
                    .map_err(Into::into),
                None => Ok(QuestionRoute::NoMatch),
            }
        })
    }

    fn claim_operator_question<'a>(
        &'a self,
        claim: &'a OperatorQuestionClaim,
    ) -> InboundCall<'a, bool> {
        Box::pin(async move {
            let hook = self.0.lock().unwrap().claim_hook.take();
            if let Some(hook) = hook {
                hook().await;
            }
            let message_id = match claim {
                OperatorQuestionClaim::Answer { message_id, .. }
                | OperatorQuestionClaim::Terminal { message_id, .. } => *message_id,
            };
            let mut state = self.0.lock().unwrap();
            state
                .question_effects
                .push(QuestionEffect::Claim(message_id));
            let competing = state.concurrent_claim.take();
            let row = state
                .rows
                .iter_mut()
                .find(|row| row.id == message_id)
                .unwrap();
            assert!(row.metadata_json.get("operator_question").is_none());
            row.metadata_json["operator_question"] =
                serde_json::to_value(competing.as_ref().unwrap_or(claim)).unwrap();
            Ok(competing.is_none())
        })
    }

    fn apply_operator_question<'a>(
        &'a self,
        channel: &'a ChannelConfig,
        message: &'a CommsMessage,
        claim: &'a OperatorQuestionClaim,
    ) -> InboundCall<'a, AppliedQuestion> {
        Box::pin(async move {
            let controller = {
                let mut state = self.0.lock().unwrap();
                let stored = state.rows.iter().find(|row| row.id == message.id).unwrap();
                assert_eq!(
                    stored.metadata_json["operator_question"],
                    serde_json::to_value(claim).unwrap()
                );
                state
                    .question_effects
                    .push(QuestionEffect::Apply(message.id));
                if let Some(result) = state.question_applications.pop_front() {
                    return result.map_err(Into::into);
                }
                state
                    .question_controller
                    .clone()
                    .expect("registered prompt controller")
            };
            controller
                .apply_claim(channel, message, claim)
                .await
                .map_err(Into::into)
        })
    }

    fn complete_operator_message(&self, message_id: Uuid, session_id: Uuid) -> InboundCall<'_, ()> {
        Box::pin(async move {
            let mut state = self.0.lock().unwrap();
            state
                .question_effects
                .push(QuestionEffect::Complete(message_id, session_id));
            if state.question_completion_failures > 0 {
                state.question_completion_failures -= 1;
                return Err("fixture completion write failure".into());
            }
            let row = state
                .rows
                .iter_mut()
                .find(|row| row.id == message_id)
                .unwrap();
            row.metadata_json
                .as_object_mut()
                .unwrap()
                .remove("operator_pending");
            row.session_id = Some(session_id);
            Ok(())
        })
    }

    fn operator_question_feedback<'a>(
        &'a self,
        _: &'a ChannelConfig,
        chat_id: &'a str,
        thread_id: Option<&'a str>,
        feedback: OperatorQuestionFeedback,
    ) -> BoxFut<'a, ()> {
        Box::pin(async move {
            self.0
                .lock()
                .unwrap()
                .question_effects
                .push(QuestionEffect::Feedback(
                    chat_id.to_owned(),
                    thread_id.map(str::to_owned),
                    feedback,
                ));
            let gate = self.0.lock().unwrap().feedback_gate.take();
            if let Some((entered, release)) = gate {
                entered.notify_one();
                release.notified().await;
            }
        })
    }

    fn emit_message_received<'a>(&'a self, message: &'a CommsMessage) -> InboundCall<'a, ()> {
        Box::pin(async move {
            self.0
                .lock()
                .unwrap()
                .effects
                .push(Effect::Event(label(message)));
            Ok(())
        })
    }
}

fn label(message: &CommsMessage) -> String {
    message
        .platform_message_id
        .clone()
        .expect("fixture message ID")
}

pub fn session(id: Uuid, status: &str) -> ActionSession {
    ActionSession {
        id,
        seq_num: None,
        status: status.into(),
        terminal: true,
    }
}

pub struct Fixture {
    pub sink: Arc<HubInboundSink>,
    pub state: Arc<Mutex<State>>,
    pub adapter: Arc<Adapter>,
    pub files_home: tempfile::TempDir,
}

impl Fixture {
    pub fn new(kind: &str, policy: Value, auto_create_sessions: bool) -> Self {
        Self::config(kind, policy, auto_create_sessions, None)
    }

    pub fn config(
        kind: &str,
        policy: Value,
        auto_create_sessions: bool,
        transcriber: Option<Arc<dyn Transcriber>>,
    ) -> Self {
        let files_home = tempfile::tempdir().unwrap();
        let builder = DirBuilder::new();
        #[cfg(unix)]
        let builder = {
            let mut builder = builder;
            builder.mode(0o700);
            builder
        };
        builder
            .create(files_home.path().join("comms_attachments"))
            .unwrap();
        let channel = ChannelConfig {
            id: Uuid::new_v4(),
            channel_type: kind.into(),
            name: CHANNEL.into(),
            enabled: true,
            config_json: policy.as_object().expect("fixture policy").clone(),
            webhook_secret: None,
        };
        let adapter = Arc::new(Adapter::default());
        let active = Arc::new(Active(ActiveChannel {
            config: channel.clone(),
            adapter: adapter.clone(),
        }));
        let state = Arc::new(Mutex::new(State {
            channel,
            identities: HashMap::new(),
            sessions: HashMap::new(),
            attachments: Vec::new(),
            rows: Vec::new(),
            attached: HashMap::new(),
            effects: Vec::new(),
            channel_gate: None,
            bind_gate: None,
            insert: None,
            uncertain_attempt: None,
            pending_commit: false,
            callback_allowed: false,
            accept_callback: false,
            consume: None,
            operator_target: None,
            operator_conversation: Some(OperatorConversation {
                conversation_id: "dm:42".into(),
                session_id: None,
                identity_id: None,
            }),
            operator_conversation_error: false,
            operator_target_error: false,
            pending_action_failure: None,
            operator_action_gate: None,
            question_effects: Vec::new(),
            question_routes: HashMap::new(),
            question_applications: VecDeque::new(),
            question_completion_failures: 0,
            concurrent_claim: None,
            question_controller: None,
            claim_hook: None,
            operator_offline: false,
            notice_claim_error: false,
            notice_claim_hook: None,
            feedback_gate: None,
        }));
        let (_, config) = config_channel(ConfigEpoch {
            revision: 1,
            active_values: Arc::new(Map::from_iter([
                (ATTACHMENT_CAP_KEY.to_owned(), json!(CAP)),
                (
                    "voice.transcription_timeout_seconds".to_owned(),
                    json!(VOICE_TIMEOUT_SECONDS),
                ),
                (
                    "communications.auto_create_sessions".to_owned(),
                    json!(auto_create_sessions),
                ),
            ])),
        });
        let sink = HubInboundSink::new(
            Arc::new(Backend(state.clone())),
            active,
            config,
            files_home.path(),
        )
        .unwrap();
        let sink = match transcriber {
            Some(transcriber) => sink.with_transcriber(transcriber),
            None => sink,
        };
        Self {
            sink: Arc::new(sink),
            state,
            adapter,
            files_home,
        }
    }

    pub fn root(&self) -> PathBuf {
        self.files_home.path().join("comms_attachments")
    }
}

pub fn inbound(id: &str, user: &str, destination: &str) -> InboundMessage {
    InboundMessage {
        content: format!("fixture {id}"),
        content_type: "text".into(),
        platform_message_id: Some(id.into()),
        platform_thread_id: None,
        platform_destination: destination.into(),
        sender: Some(PlatformIdentity {
            platform_user_id: user.into(),
            display_name: Some("Fixture Actor".into()),
        }),
        attachments: Vec::new(),
        metadata: Map::new(),
    }
}

pub fn telegram(id: &str, user: &str, kind: &str) -> InboundMessage {
    let mut message = inbound(id, user, DESTINATION);
    message
        .metadata
        .insert("conversation_type".into(), json!(kind));
    message
        .metadata
        .insert("chat_id".into(), json!(DESTINATION));
    message
}

pub fn attachment(name: &str) -> InboundAttachment {
    InboundAttachment {
        platform_file_id: "fixture-file-id".into(),
        filename: Some(name.into()),
        content_type: Some("text/plain".into()),
        media_type: None,
    }
}
