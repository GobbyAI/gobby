//! Daemon-internal operator I/O for the native communications owner.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, Weak};

use gobby_comms::adapter::{AdapterError, ChannelAdapter, InboundMessage};
use gobby_comms::attachment_send::operator::recorded_dm;
use gobby_comms::attachments::tools::AttachmentTools;
use gobby_comms::attachments::{
    BindingComms, BindingSession, ConversationBindings, TELEGRAM_AGENT_TARGETS,
};
use gobby_comms::inbound::{HubInboundSink, OperatorTarget, TranscribeError, Transcriber};
use gobby_comms::inbound_access::{allowed_senders, evaluate_group_message};
use gobby_comms::model::{ChannelConfig, CommsMessage, Direction};
use gobby_comms::polling::{InboundSink, SinkError};
use gobby_comms::runtime::{ActiveChannel, ActiveChannels, AdapterFactory, ChannelRuntime};
use gobby_comms::send::SendError;
use gobby_comms::store::StoreError;
use gobby_comms::telegram_actions::OperatorConversation;
use gobby_comms::telegram_adapter::{
    CallbackAdmission, CallbackCandidate, CallbackGrant, ChannelConfigWriter, TelegramAdapter,
};
use gobby_comms::telegram_fallback::{
    FallbackComms, FallbackSession, SessionEnded, fallback_telegram_targets,
};
use gobby_core::admission::Caller;
use gobby_core::family::ConfigEpoch;
use gobby_core::postgres_pool::{FenceCapture, Pool};
use gobby_core::route_family::BoxFut;
use gobby_sessions::events::StatusEffects;
use gobby_sessions::mutate::StatusSink;
use gobby_voice::stt::{SttEngine, TranscribeRequest, TranscriptionTask, WhisperSettings};
use serde_json::{Map, Value, json};
use tokio::sync::{Mutex, mpsc, watch};
use tokio::time::Instant;
use tokio_postgres::Row;
use uuid::Uuid;

use super::outbound::{NativeSend, Outgoing};
use super::telegram::binding_result;
use super::{NativeCommsInputs, RuntimeView};

mod mirror_read;
mod settled;
mod store;
use settled::Settled;
use store::{OperatorStore, ProjectSessions};

/// Builds a Telegram adapter with the writer owned by this composition.
pub type TelegramAdapterBuilder =
    dyn Fn(Arc<dyn ChannelConfigWriter>) -> TelegramAdapter + Send + Sync;

/// Dependencies that must be available before the owner shares the inbound sink.
#[derive(Default)]
pub struct OperatorIoInputs {
    pub stt_engine: Option<Arc<dyn SttEngine>>,
    pub transcript_roots: Vec<PathBuf>,
    pub telegram_adapter: Option<Arc<TelegramAdapterBuilder>>,
}

pub(super) struct NativeOperator {
    store: Arc<OperatorStore>,
    bindings: Arc<ConversationBindings>,
    tools: AttachmentTools,
    inbound: OnceLock<Weak<HubInboundSink>>,
    builder: Option<Arc<TelegramAdapterBuilder>>,
    settled: Settled,
    /// The status listener's queue, once a listener has been handed out.
    transitions: OnceLock<mpsc::UnboundedSender<Transition>>,
}

impl NativeOperator {
    pub(super) fn new(
        inputs: &NativeCommsInputs,
        view: Arc<RuntimeView>,
        sender: NativeSend,
        operator: OperatorIoInputs,
        _home: &Path,
        config: &watch::Receiver<ConfigEpoch>,
    ) -> (Arc<Self>, Option<Arc<dyn Transcriber>>) {
        let engine = operator.stt_engine;
        let store = Arc::new(OperatorStore {
            pool: inputs.pool.clone(),
            machine: inputs.machine_id,
            view,
            sender,
            roots: operator.transcript_roots.into(),
            writes: Arc::default(),
        });
        let bindings = Arc::new(ConversationBindings::new(store.clone()));
        let owner = Arc::new(Self {
            tools: AttachmentTools::new(bindings.clone()),
            bindings,
            store,
            inbound: OnceLock::new(),
            builder: operator.telegram_adapter,
            settled: Settled::default(),
            transitions: OnceLock::new(),
        });
        (
            owner,
            engine.map(|engine| {
                Arc::new(LocalSpeech(engine, config.clone())) as Arc<dyn Transcriber>
            }),
        )
    }

    pub(super) fn bind_sink(&self, inbound: &Arc<HubInboundSink>) {
        let _ = self.inbound.set(Arc::downgrade(inbound));
    }

    fn sink(&self) -> Result<Arc<HubInboundSink>, SinkError> {
        self.inbound
            .get()
            .and_then(Weak::upgrade)
            .ok_or_else(|| "operator sink unavailable".into())
    }

    pub(super) fn telegram_adapter(&self, factory: &dyn AdapterFactory) -> Arc<dyn ChannelAdapter> {
        if self.builder.is_none()
            && let Some(adapter) = factory.adapter("telegram")
        {
            return adapter;
        }
        let admission = Arc::new(OwnerAdmission {
            store: self.store.clone(),
            adapter: OnceLock::new(),
        });
        let writer = self.channel_config_writer();
        let adapter = match &self.builder {
            Some(build) => build(writer),
            None => TelegramAdapter::new(writer),
        };
        let adapter: Arc<dyn ChannelAdapter> =
            Arc::new(adapter.with_callback_admission(admission.clone()));
        let _ = admission.adapter.set(Arc::downgrade(&adapter));
        adapter
    }

    /// Restores the published channel's targets, then reconciles each restored session
    /// (Python's `_restore_telegram_targets`, whose drain runs in `start_channel` here).
    /// Failures are logged by kind and never fail the activation.
    pub(super) async fn restore_and_reconcile(&self, channel: &ChannelConfig) {
        if channel.channel_type != "telegram" {
            return;
        }
        let restored = self.bindings.restore_telegram_targets(channel).await;
        for session_id in restored {
            // A session with a row keeps its own project; only a deleted one takes the
            // channel's operator project (Python's `deleted` transition).
            let project = match BindingComms::session(self.store.as_ref(), session_id).await {
                Ok(Some(row)) => row.project_id,
                Ok(None) => operator_project(channel),
                Err(_) => {
                    tracing::error!(session = %session_id, error_kind = "store", "failed to read a restored Telegram target");
                    continue;
                }
            };
            let Some(project) = project else { continue };
            let scoped = ProjectSessions {
                store: &self.store,
                project,
            };
            let ended = SessionEnded {
                session_id,
                project_id: Some(project),
            };
            fallback_telegram_targets(&self.bindings, &scoped, &ended).await;
        }
    }

    /// Drains the project's waiting messages, then rebinds or clears what the session held, in
    /// Python's order. `deleted_project` places a session whose row is gone. The first failed
    /// drain is returned once everything else has run.
    async fn reconcile_status(
        &self,
        id: Uuid,
        deleted_project: Option<Uuid>,
    ) -> Result<(), SinkError> {
        let Some(project) = BindingComms::session(self.store.as_ref(), id)
            .await?
            .and_then(|row| row.project_id)
            .or(deleted_project)
        else {
            return Ok(());
        };
        let mut drained = Ok(());
        for selected in self.store.view.active_channels() {
            if operator_project(&selected.config) != Some(project) {
                continue;
            }
            let result = match self.sink() {
                Ok(sink) => {
                    sink.idle_verified(&selected.config.name, selected.config.id)
                        .await
                }
                Err(error) => Err(error),
            };
            if result.is_err() {
                tracing::error!(channel = %selected.config.id, error_kind = "drain", "failed to drain operator messages");
            }
            drained = drained.and(result);
        }
        let scoped = ProjectSessions {
            store: &self.store,
            project,
        };
        let ended = SessionEnded {
            session_id: id,
            project_id: Some(project),
        };
        fallback_telegram_targets(&self.bindings, &scoped, &ended).await;
        drained
    }

    /// The sink of committed status effects. It only queues: one worker handles the transitions
    /// in order, each under the lease it was committed under, so a transition that outlives its
    /// lease writes nothing. Call it on the daemon's runtime, which the worker is spawned on.
    pub(super) fn status_listener(self: &Arc<Self>) -> StatusSink {
        let queue = self
            .transitions
            .get_or_init(|| {
                let (queue, mut transitions) = mpsc::unbounded_channel::<Transition>();
                let owner = Arc::downgrade(self);
                tokio::spawn(async move {
                    while let Some(next) = transitions.recv().await {
                        let Some(owner) = owner.upgrade() else { break };
                        let work = owner.reconcile_status(next.session, Some(next.project));
                        if next.lease.scope(work).await.is_err() {
                            tracing::warn!(session = %next.session, "could not reconcile a session's status change");
                        }
                    }
                });
                queue
            })
            .clone();
        let pool = Arc::clone(&self.store.pool);
        Arc::new(move |effects: StatusEffects| {
            let Some(transition) = effects.transition else {
                return;
            };
            // A closed queue means the owner is gone, and nobody is left to reconcile for.
            let _ = queue.send(Transition {
                session: transition.session_id,
                project: transition.project_id,
                lease: FenceCapture::current_for(&pool).unwrap_or_else(|| pool.capture_fence()),
            });
        })
    }

    pub(super) async fn attached_session(
        &self,
        channel: Uuid,
        conversation: &str,
    ) -> Result<Option<Uuid>, StoreError> {
        binding_result(self.bindings.attached_session(channel, conversation).await)
    }

    /// The enrolled operator's direct conversation on the stored channel: `None` unless the
    /// channel names one operator whose identity records a chat.
    pub(super) async fn operator_conversation(
        &self,
        channel_name: &str,
    ) -> Result<Option<OperatorConversation>, StoreError> {
        let pool = &self.store.pool;
        let Some(channel) = gobby_comms::store::channel_by_name(pool, channel_name)
            .await?
            .filter(|channel| channel.enabled && channel.channel_type == "telegram")
        else {
            return Ok(None);
        };
        let mut senders = allowed_senders(&channel.config_json).into_iter();
        let (Some(sender), None) = (senders.next(), senders.next()) else {
            return Ok(None);
        };
        let Some(operator) =
            gobby_comms::store::inbound_identity(pool, channel.id, &sender).await?
        else {
            return Ok(None);
        };
        let Some(chat) = recorded_dm(&operator.metadata) else {
            return Ok(None);
        };
        let conversation_id = format!("dm:{chat}");
        Ok(Some(OperatorConversation {
            session_id: self.attached_session(channel.id, &conversation_id).await?,
            identity_id: Some(operator.identity.id),
            conversation_id,
        }))
    }

    pub(super) async fn reconcile_operator_target(
        &self,
        channel: &ChannelConfig,
        conversation: &str,
    ) -> Result<OperatorTarget, StoreError> {
        let Some(project) = operator_project(channel) else {
            return Ok(OperatorTarget::Nobody);
        };
        let sessions = ProjectSessions {
            store: &self.store,
            project,
        };
        let target = self
            .bindings
            .reconcile_operator(channel, Some(conversation), &sessions)
            .await;
        Ok(binding_result(target.map(Some))?.unwrap_or(OperatorTarget::Nobody))
    }
}

/// One committed status change, with the lease it was committed under.
struct Transition {
    session: Uuid,
    project: Uuid,
    lease: FenceCapture,
}

impl OperatorIo for NativeOperator {
    fn start_channel<'a>(
        &'a self,
        channel: &'a ChannelConfig,
    ) -> BoxFut<'a, Result<(), SinkError>> {
        Box::pin(async move {
            let runtime = self
                .store
                .runtime()
                .ok_or("communications runtime unavailable")?;
            let channel = gobby_comms::store::channel_by_name(&self.store.pool, &channel.name)
                .await?
                .filter(|row| row.enabled && row.id == channel.id)
                .ok_or("communications channel unavailable")?;
            runtime.activate(&channel).await?;
            // Python drains inside its restore, before polling; here the drain follows
            // activation, and every idle poll drains too.
            let drained = match self.sink() {
                Ok(sink) => sink.idle_verified(&channel.name, channel.id).await,
                Err(error) => Err(error),
            };
            if drained.is_err() {
                tracing::error!(channel = %channel.id, error_kind = "drain", "failed to drain operator messages");
            }
            Ok(())
        })
    }

    fn session_status_changed(&self, id: Uuid) -> BoxFut<'_, Result<(), SinkError>> {
        Box::pin(self.reconcile_status(id, None))
    }

    fn attachment_tools(&self) -> &AttachmentTools {
        &self.tools
    }

    fn open_mirror<'a>(
        &'a self,
        caller: &'a Caller,
        session: Uuid,
        path: &'a Path,
    ) -> BoxFut<'a, Result<Option<(File, u64)>, StoreError>> {
        Box::pin(async move {
            let Caller::BrowserConfined(scope) = caller else {
                return Ok(None);
            };
            let (Ok(project), Ok(user)) = (
                scope.project_id.parse::<Uuid>(),
                scope.user_id.parse::<Uuid>(),
            ) else {
                return Ok(None);
            };
            if scope.session_id.as_deref().and_then(|id| id.parse().ok()) != Some(session) {
                return Ok(None);
            }
            let binding = self
                .bindings
                .raw_bindings()
                .into_iter()
                .any(|binding| binding.session_id == session);
            if !binding {
                return Ok(None);
            }
            let row = self.store.pool.get().await?.query_opt(
                "SELECT s.transcript_path FROM sessions s JOIN machines m ON m.id = s.machine_id
                 WHERE s.id = $1 AND s.project_id = $2 AND m.owner_user_id = $3 AND s.machine_id = $4",
                &[&session, &project, &user, &self.store.machine],
            ).await?;
            let stored: Option<String> = row.map(|row| row.try_get(0)).transpose()?.flatten();
            if stored.as_deref().map(std::ffi::OsStr::new) != Some(path.as_os_str()) {
                return Ok(None);
            }
            let (roots, path) = (self.store.roots.clone(), path.to_owned());
            let file = tokio::task::spawn_blocking(move || open_transcript(&roots, &path))
                .await
                .map_err(|_| StoreError::Insert)?;
            Ok(file.map(|file| (file, self.bindings.attachment_mirror_offset(session))))
        })
    }

    fn channel_config_writer(&self) -> Arc<dyn ChannelConfigWriter> {
        self.store.clone()
    }
}

fn stt_enabled(values: &Map<String, Value>) -> bool {
    ["voice.enabled", "voice.stt_enabled"]
        .iter()
        .all(|key| values.get(*key).and_then(Value::as_bool) == Some(true))
}

struct LocalSpeech(Arc<dyn SttEngine>, watch::Receiver<ConfigEpoch>);

impl Transcriber for LocalSpeech {
    fn available(&self) -> bool {
        stt_enabled(&self.1.borrow().active_values) && self.0.is_available()
    }

    fn transcribe<'a>(
        &'a self,
        audio: &'a [u8],
        mime_type: &'a str,
        deadline: Instant,
    ) -> BoxFut<'a, Result<String, TranscribeError>> {
        Box::pin(async move {
            let values = Arc::clone(&self.1.borrow().active_values);
            if !stt_enabled(&values) {
                return Err(TranscribeError);
            }
            self.0
                .transcribe_configured(
                    TranscribeRequest {
                        audio,
                        mime_type,
                        deadline: deadline.into_std(),
                        task: TranscriptionTask::Transcribe,
                        language: None,
                        prompt: None,
                    },
                    WhisperSettings::from_values(&values),
                )
                .await
                .map(|result| result.text)
                .map_err(|_| TranscribeError)
        })
    }
}

#[cfg(unix)]
fn open_transcript(roots: &[PathBuf], path: &Path) -> Option<File> {
    use gobby_core::checkout_paths::Target;
    use rustix::fs::{Mode, OFlags, open};
    if !roots.iter().any(|root| path.strip_prefix(root).is_ok()) {
        return None;
    }
    let root = open(
        "/",
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .ok()?;
    Target::below(&root, path.strip_prefix("/").ok()?)
        .ok()?
        .open_file()
        .ok()
}

#[cfg(not(unix))]
fn open_transcript(_: &[PathBuf], _: &Path) -> Option<File> {
    None
}

fn operator_project(channel: &ChannelConfig) -> Option<Uuid> {
    channel
        .config_json
        .get("operator_project_id")?
        .as_str()?
        .parse()
        .ok()
}

struct OwnerAdmission {
    store: Arc<OperatorStore>,
    adapter: OnceLock<Weak<dyn ChannelAdapter>>,
}

impl OwnerAdmission {
    fn owns(&self, selected: &ActiveChannel) -> bool {
        self.adapter
            .get()
            .and_then(Weak::upgrade)
            .is_some_and(|adapter| Arc::ptr_eq(&adapter, &selected.adapter))
    }
}

impl CallbackAdmission for OwnerAdmission {
    fn admit<'a>(&'a self, candidate: &'a CallbackCandidate) -> BoxFut<'a, Option<CallbackGrant>> {
        Box::pin(async move {
            let selected = self
                .store
                .select(candidate.channel_id)
                .filter(|entry| self.owns(entry))?;
            let row = self
                .store
                .channel(candidate.channel_id)
                .await
                .ok()
                .flatten()?;
            if row.name != selected.config.name || !row.enabled || row.channel_type != "telegram" {
                return None;
            }
            if candidate.action.as_deref() == Some("agent_target") {
                let (_, sender) = operator_scope(&row)?;
                if candidate.sender_id != sender
                    || candidate.chat_id != sender
                    || candidate.topic_id.is_some()
                    || candidate.source_id.is_none()
                {
                    return None;
                }
            } else {
                if !decision_sender_allowed(&row, candidate) {
                    return None;
                }
                // Decision callbacks still follow their durable source and action checks.
                let source =
                    gobby_comms::store::get_message(&self.store.pool, candidate.source_id?)
                        .await
                        .ok()
                        .flatten()?;
                if !source_matches(&source, row.id, &candidate.chat_id, &candidate.message_id) {
                    return None;
                }
            }
            Some(CallbackGrant(candidate.keyboard_generation))
        })
    }

    fn is_current(&self, _: &CallbackGrant) -> bool {
        self.store
            .view
            .active_channels()
            .iter()
            .any(|entry| self.owns(entry))
    }
}

fn operator_scope(channel: &ChannelConfig) -> Option<(Uuid, String)> {
    let project = operator_project(channel)?;
    let mut senders = allowed_senders(&channel.config_json).into_iter();
    let sender = senders.next()?;
    senders.next().is_none().then_some((project, sender))
}

fn decision_sender_allowed(channel: &ChannelConfig, candidate: &CallbackCandidate) -> bool {
    if candidate.chat_id == candidate.sender_id && candidate.topic_id.is_none() {
        let allowed = allowed_senders(&channel.config_json);
        return allowed.contains(&candidate.sender_id) || allowed.contains("*");
    }
    if !candidate.chat_id.parse::<i64>().is_ok_and(|id| id < 0) {
        return false;
    }
    let message = InboundMessage {
        content: String::new(),
        content_type: "callback".into(),
        platform_message_id: None,
        platform_thread_id: None,
        platform_destination: candidate.chat_id.clone(),
        sender: None,
        attachments: Vec::new(),
        metadata: Map::from_iter([
            ("is_group".into(), json!(true)),
            ("chat_id".into(), json!(candidate.chat_id)),
            ("external_user_id".into(), json!(candidate.sender_id)),
        ]),
    };
    evaluate_group_message(&channel.config_json, &message).authorized
}

pub(super) fn is_agent_menu(channel: &ChannelConfig, row: &CommsMessage) -> bool {
    channel.channel_type == "telegram"
        && operator_project(channel).is_some()
        && row.content_type == "callback"
        && row.metadata_json["callback_action"] == "agent_target"
}

fn source_matches(row: &CommsMessage, channel: Uuid, chat: &str, message: &str) -> bool {
    row.channel_id == channel
        && row.direction == Direction::Outbound
        && row.platform_message_id.as_deref() == Some(message)
        && row.metadata_json["platform_destination"].as_str() == Some(chat)
}

fn value_uuid(value: &Value) -> Option<Uuid> {
    value.as_str()?.parse().ok()
}

impl NativeOperator {
    pub(super) async fn agent_menu(
        &self,
        channel: &ChannelConfig,
        row: &CommsMessage,
        commit: bool,
    ) -> Result<bool, SinkError> {
        // A commit keeps the selection its settle admitted; it never selects by id again.
        let selected = if commit {
            self.settled.take(row.id)
        } else {
            self.store.select(channel.id)
        };
        let Some(selected) = selected.filter(|entry| {
            entry.config.name == channel.name && channel.channel_type == "telegram"
        }) else {
            return Ok(false);
        };
        let Some((project, chat)) = operator_scope(channel) else {
            return Ok(false);
        };
        let chat = chat.as_str();
        let metadata = &row.metadata_json;
        if metadata["chat_id"].as_str() != Some(chat)
            || metadata["user_id"].as_str() != Some(chat)
            || metadata["conversation_type"] != "private"
            || row.platform_thread_id.is_some()
            || metadata["callback_status"] != "ok"
            || value_uuid(&metadata["callback_project_id"]) != Some(project)
        {
            return Ok(false);
        }
        let Some(source) = value_uuid(&metadata["callback_source_id"]) else {
            return Ok(false);
        };
        let source = gobby_comms::store::get_message(&self.store.pool, source).await?;
        if !source.is_some_and(|source| {
            let known_id = metadata["callback_source_message_id"]
                .as_str()
                .unwrap_or_default();
            source_matches(&source, channel.id, chat, known_id)
                && source.metadata_json["callback_action"] == "agent_target"
                && value_uuid(&source.metadata_json["agent_channel_id"]) == Some(channel.id)
        }) {
            return self
                .menu_refusal(&selected, chat, "This agent menu is invalid.")
                .await;
        }
        let choice = serde_json::from_str::<Value>(&row.content).unwrap_or(Value::Null);
        let target = value_uuid(&choice["session_id"]).filter(|_| {
            choice["op"] == "set" && value_uuid(&choice["channel_id"]) == Some(channel.id)
        });
        let Some(target) = target else {
            return self
                .menu_refusal(&selected, chat, "This agent choice is invalid.")
                .await;
        };
        let scope = ProjectSessions {
            store: &self.store,
            project,
        };
        let Some(session) = scope.session(target).await? else {
            return self
                .menu_refusal(&selected, chat, "This agent is no longer running.")
                .await;
        };
        if !scope.eligible(&session, false).await? {
            return self
                .menu_refusal(&selected, chat, "This agent is no longer running.")
                .await;
        }
        if !commit {
            self.settled.keep(row.id, selected);
            return Ok(true);
        }
        if !self.current(&selected) {
            return Ok(false);
        }
        let conversation = format!("dm:{chat}");
        let switch =
            self.bindings
                .switch_conversation(&channel.name, channel.id, &conversation, target);
        if store::ADMITTED
            .scope(selected.clone(), switch)
            .await
            .is_err()
        {
            return self
                .menu_refusal(&selected, chat, "This agent choice could not be saved.")
                .await;
        }
        Ok(true)
    }

    /// Drops whatever the press `row` settled under; its inbound batch has ended.
    pub(super) fn release_press(&self, row: Uuid) {
        drop(self.settled.take(row));
    }

    fn current(&self, selected: &ActiveChannel) -> bool {
        self.store
            .view
            .active_channel(&selected.config.name)
            .is_some_and(|active| {
                active.config.id == selected.config.id
                    && Arc::ptr_eq(&active.adapter, &selected.adapter)
            })
    }

    async fn menu_refusal(
        &self,
        selected: &ActiveChannel,
        chat: &str,
        reason: &str,
    ) -> Result<bool, SinkError> {
        if self.current(selected) {
            let metadata = Map::from_iter([("platform_destination".into(), json!(chat))]);
            let outgoing = Outgoing::text(reason, None, metadata, None);
            // A refused adapter call left a failed row and a log line, and the press stays
            // refused. A refusal that was not recorded fails the press.
            self.store
                .sender
                .deliver(selected.clone(), outgoing)
                .await
                .map_err(|_| "the menu refusal was not sent")?;
        }
        Ok(false)
    }
}

/// Operations reached through the composed native owner.
pub trait OperatorIo: Send + Sync {
    fn start_channel<'a>(&'a self, channel: &'a ChannelConfig)
    -> BoxFut<'a, Result<(), SinkError>>;

    fn session_status_changed(&self, session_id: Uuid) -> BoxFut<'_, Result<(), SinkError>>;

    fn attachment_tools(&self) -> &AttachmentTools;

    fn open_mirror<'a>(
        &'a self,
        caller: &'a Caller,
        session_id: Uuid,
        transcript_path: &'a Path,
    ) -> BoxFut<'a, Result<Option<(File, u64)>, StoreError>>;

    fn channel_config_writer(&self) -> Arc<dyn ChannelConfigWriter>;
}
