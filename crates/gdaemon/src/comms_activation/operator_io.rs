//! Daemon-internal operator I/O for the native communications owner.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, Weak};

use gobby_chat::ws_heartbeat::ChatRuntime;
use gobby_comms::adapter::{AdapterError, ChannelAdapter};
use gobby_comms::attachment_send::operator::recorded_dm;
use gobby_comms::attachments::tools::AttachmentTools;
use gobby_comms::attachments::{
    BindingComms, BindingSession, ConversationBindings, TELEGRAM_AGENT_TARGETS,
};
use gobby_comms::inbound::{HubInboundSink, OperatorTarget, TranscribeError, Transcriber};
use gobby_comms::inbound_access::allowed_senders;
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
use gobby_comms::telegram_press::{Press, sender_admitted};
use gobby_comms::telegram_questions::QUESTION_ACTION;
use gobby_core::admission::Caller;
use gobby_core::family::{ConfigEpoch, FramePublisher};
use gobby_core::postgres_pool::{FenceCapture, Pool};
use gobby_core::route_family::BoxFut;
use gobby_sessions::events::StatusEffects;
use gobby_sessions::mutate::StatusSink;
use gobby_voice::stt::{SttEngine, TranscribeRequest, TranscriptionTask, WhisperSettings};
use serde_json::{Map, Value};
use tokio::sync::{Mutex, mpsc, watch};
use tokio::time::Instant;
use tokio_postgres::Row;
use uuid::Uuid;

use super::outbound::{NativeSend, Outgoing};
use super::telegram::binding_result;
use super::{NativeCommsInputs, RuntimeView};

mod menu;
mod mirror_read;
mod settled;
mod store;
pub(super) use menu::{is_agent_command, is_agent_menu};
use settled::Settled;
pub(super) use settled::is_question_press;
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
    /// The chat behind comms sessions. Without one, no press answers a decision.
    pub chat_backend: Option<Arc<ChatRuntime>>,
    /// Where the browser hears that messages changed. Without one, nobody is told.
    pub publisher: Option<Arc<dyn FramePublisher>>,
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
    pub(super) fn transcript_bindings(&self) -> Arc<ConversationBindings> {
        Arc::clone(&self.bindings)
    }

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

    async fn admitted(&self, candidate: &CallbackCandidate) -> Result<bool, StoreError> {
        let selected = self.store.select(candidate.channel_id);
        let Some(selected) = selected.filter(|entry| self.owns(entry)) else {
            return Ok(false);
        };
        let Some(row) = self.store.channel(candidate.channel_id).await? else {
            return Ok(false);
        };
        if row.name != selected.config.name || !row.enabled || row.channel_type != "telegram" {
            return Ok(false);
        }
        let Some(source_id) = candidate.source_id else {
            return Ok(false);
        };
        let (sender, chat) = (&candidate.sender_id, &candidate.chat_id);
        let in_topic = candidate.topic_id.is_some();
        if candidate.action.as_deref() == Some("agent_target") {
            return Ok(operator_scope(&row)
                .is_some_and(|(_, operator)| *sender == operator && *chat == operator)
                && !in_topic);
        }
        // A button of a stored message still follows its durable source.
        let source = gobby_comms::store::get_message(&self.store.pool, source_id).await?;
        let message = &candidate.message_id;
        if !source.is_some_and(|source| source_matches(&source, row.id, chat, message)) {
            return Ok(false);
        }
        if candidate.action.as_deref() == Some(QUESTION_ACTION) {
            return Ok(sender_admitted(&row, sender, chat, in_topic));
        }
        let press = Press {
            channel_id: row.id,
            decision_id: source_id,
            sender_id: sender.clone(),
            chat_id: chat.clone(),
            in_topic,
        };
        let allowed = press.allowed(&self.store.pool).await?;
        if !allowed {
            tracing::warn!(channel_id = %row.id, "a Telegram decision press was refused");
        }
        Ok(allowed)
    }
}

impl CallbackAdmission for OwnerAdmission {
    fn admit<'a>(
        &'a self,
        candidate: &'a CallbackCandidate,
    ) -> BoxFut<'a, Result<Option<CallbackGrant>, StoreError>> {
        Box::pin(async move {
            let admitted = self.admitted(candidate).await?;
            Ok(admitted.then_some(CallbackGrant(candidate.keyboard_generation)))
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

fn source_matches(row: &CommsMessage, channel: Uuid, chat: &str, message: &str) -> bool {
    row.channel_id == channel
        && row.direction == Direction::Outbound
        && row.platform_message_id.as_deref() == Some(message)
        && row.metadata_json["platform_destination"].as_str() == Some(chat)
}

fn value_uuid(value: &Value) -> Option<Uuid> {
    value.as_str()?.parse().ok()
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
