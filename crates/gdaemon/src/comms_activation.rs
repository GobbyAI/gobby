//! Dormant daemon composition for the native communications owner.

pub mod attachment_delivery;
mod channel_credentials;
pub mod channel_owner;
pub mod chat_backend;
mod chat_comms;
pub mod chat_sessions;
pub mod chat_transport;
mod inbound_store;
pub mod ingress;
pub mod lifetime;
mod native_actions;
pub mod operator_directory;
mod operator_io;
pub mod operator_reports;
pub mod outbound;
pub mod providers;
pub mod telegram;
pub(crate) mod telegram_speech;
mod transcript;

pub use operator_io::{OperatorIo, OperatorIoInputs};

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock, Weak};

use gobby_agents::messaging::WakeDispatcher;
use gobby_comms::adapter::{AdapterCall, AdapterError, ChannelAdapter, SecretLookup};
use gobby_comms::answer_ledger::HubAnswerLedger;
use gobby_comms::inbound::{HubInboundSink, InboundComms};
use gobby_comms::model::ChannelConfig;
use gobby_comms::polling::{DEFAULT_POLL_INTERVAL, InboundSink, PollingManager, SinkError};
use gobby_comms::responder::CommunicationsResponder;
use gobby_comms::runtime::{
    ActiveChannel, ActiveChannels, AdapterFactory, ChannelRuntime, Gate, RetryPolicy,
};
use gobby_comms::telegram_decisions::DecisionLocks;
use gobby_comms::threads::{MAX_THREADS, ThreadMap};
use gobby_comms::webhook_ingress::BASE_URL_KEY;
use gobby_core::comms_mirror_read::CommsMirrorRead;
use gobby_core::family::ConfigEpoch;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_runtime::secrets::SecretStore;
use gobby_sessions::mutate::StatusSink;
use tokio::sync::watch;
use uuid::Uuid;

use self::chat_comms::NativeChatComms;
use self::chat_sessions::{ChatSessionBackend, ChatSessionParts};
use self::inbound_store::{Answers, HubInboundStore};
use self::native_actions::NativeActions;
use self::operator_io::NativeOperator;
use self::outbound::{BrowserEvents, NativeSend, NativeSendParts};
use self::telegram::decision_callbacks::native_context;

/// The connect-time key that carries the trusted webhook base (as Telegram's does).
const WEBHOOK_BASE_URL: &str = "webhook_base_url";

/// Daemon dependencies for a native owner. The adapters and action ports are supplied by
/// the composition layers that admit those surfaces.
pub struct NativeCommsInputs {
    pub pool: Arc<Pool>,
    pub machine_id: Uuid,
    pub adapters: Arc<dyn AdapterFactory>,
    pub secrets: Arc<SecretStore>,
    pub actions: CommsActions,
}

/// Who answers the calls the composed store does not answer itself.
pub enum CommsActions {
    /// The daemon, which delivers to session mailboxes and wakes their seats.
    Native(Arc<dyn WakeDispatcher>),
    Supplied(Arc<dyn InboundComms>),
}

/// The prepared sink has no worker lifecycle of its own.
pub struct PreparedComms(Arc<HubInboundSink>);

impl PreparedComms {
    fn new(
        files_home: &Path,
        store: Arc<dyn InboundComms>,
        channels: Arc<dyn ActiveChannels>,
        config: watch::Receiver<ConfigEpoch>,
        transcriber: Option<Arc<dyn gobby_comms::inbound::Transcriber>>,
    ) -> Result<Self, SinkError> {
        let sink = HubInboundSink::new(store, channels, config, files_home)?;
        let sink = match transcriber {
            Some(engine) => sink.with_transcriber(engine),
            None => sink,
        };
        Ok(Self(Arc::new(sink)))
    }

    /// The inbound sink prepared with the configured file root.
    pub fn inbound(&self) -> &HubInboundSink {
        &self.0
    }
}

/// The daemon's composed native communications owner.
pub struct CommsActivation {
    sender: NativeSend,
    inbound: PreparedComms,
    runtime: Arc<ChannelRuntime>,
    store: Arc<HubInboundStore>,
    telegram: Arc<telegram::TelegramComms>,
    operator: Arc<NativeOperator>,
    responder: Option<Arc<CommunicationsResponder>>,
    transcript: Arc<transcript::NativeTranscriptMirror>,
}

impl CommsActivation {
    /// Prepare the native owner with the configured attachment root.
    pub fn prepare(
        native_owner: bool,
        files_home: &Path,
        store: Arc<dyn InboundComms>,
        channels: Arc<dyn ActiveChannels>,
        config: watch::Receiver<ConfigEpoch>,
    ) -> Result<Option<PreparedComms>, SinkError> {
        if !native_owner {
            return Ok(None);
        }
        PreparedComms::new(files_home, store, channels, config, None).map(Some)
    }

    /// Compose the hub-backed owner without connecting adapters or looking up credentials.
    pub fn compose(
        native_owner: bool,
        files_home: &Path,
        config: watch::Receiver<ConfigEpoch>,
        inputs: NativeCommsInputs,
    ) -> Result<Option<Self>, SinkError> {
        Self::compose_with_operator_io(native_owner, files_home, config, inputs, Default::default())
    }

    /// Accepts the optional dependencies of the operator port.
    pub fn compose_with_operator_io(
        native_owner: bool,
        files_home: &Path,
        config: watch::Receiver<ConfigEpoch>,
        inputs: NativeCommsInputs,
        operator: OperatorIoInputs,
    ) -> Result<Option<Self>, SinkError> {
        Self::compose_inner(native_owner, files_home, config, inputs, operator, None)
    }

    /// Returns the operator port when it is available in the native composition.
    pub fn operator_io(&self) -> Option<&dyn OperatorIo> {
        Some(self.operator.as_ref())
    }

    /// The attachment reader owned by this activation.
    pub fn mirror_read(&self) -> Arc<dyn CommsMirrorRead> {
        self.operator.clone()
    }

    /// Constructs the dormant transcript delivery port.
    pub fn new_transcript_mirror(
        &self,
    ) -> Arc<dyn gobby_sessions::transcript_mirror::TranscriptMirror> {
        self.transcript.clone()
    }

    fn compose_inner(
        native_owner: bool,
        files_home: &Path,
        config: watch::Receiver<ConfigEpoch>,
        inputs: NativeCommsInputs,
        operator: OperatorIoInputs,
        decision_locks: Option<Arc<DecisionLocks>>,
    ) -> Result<Option<Self>, SinkError> {
        if !native_owner {
            return Ok(None);
        }
        let view = Arc::new(RuntimeView::default());
        let mut context = match &inputs.actions {
            CommsActions::Supplied(actions) => actions.decision_context().cloned(),
            // Without a chat behind the comms sessions, no press answers a decision.
            CommsActions::Native(_) => operator.chat_backend.is_some().then(|| {
                let locks = decision_locks.clone().unwrap_or_default();
                native_context(&inputs.pool, inputs.machine_id, locks)
            }),
        };
        if let (Some(context), Some(locks)) = (&context, &decision_locks)
            && !Arc::ptr_eq(&context.locks, locks)
        {
            return Err("Telegram decision composition supplied different owner locks".into());
        }
        let locks = context
            .as_ref()
            .map(|context| Arc::clone(&context.locks))
            .or(decision_locks)
            .unwrap_or_default();
        let threads = Arc::new(Mutex::new(ThreadMap::new(MAX_THREADS)));
        let limiter = Arc::new(gobby_comms::rate_limiter::TokenBucketRateLimiter::default());
        let events = Arc::new(BrowserEvents::new(operator.publisher.clone()));
        let sender = NativeSend::new(NativeSendParts {
            pool: Arc::clone(&inputs.pool),
            machine_id: inputs.machine_id,
            channels: view.clone(),
            config: config.clone(),
            limiter: Arc::clone(&limiter),
            threads: Arc::clone(&threads),
            events: events.clone(),
        });
        let telegram = |context| {
            telegram::TelegramComms::new(
                Arc::clone(&inputs.pool),
                inputs.machine_id,
                view.clone(),
                sender.clone(),
                context,
                Arc::clone(&locks),
            )
        };
        let responder = match (&inputs.actions, &operator.chat_backend, &mut context) {
            (CommsActions::Native(_), Some(runtime), Some(context)) => {
                let (pool, machine_id) = (&inputs.pool, inputs.machine_id);
                let comms = Arc::new(NativeChatComms {
                    pool: Arc::clone(pool),
                    view: view.clone(),
                    sender: sender.clone(),
                    telegram: telegram(None),
                    decisions: context.clone(),
                });
                let backend = ChatSessionBackend::new(ChatSessionParts {
                    runtime: Arc::clone(runtime),
                    comms: comms.clone(),
                    pool: Arc::clone(pool),
                    machine_id,
                    config: config.clone(),
                });
                let backend = match &operator.telegram_reply_speech {
                    Some(speech) => backend.with_telegram_speech(Arc::clone(speech), comms.clone()),
                    None => backend,
                };
                let responder = Arc::new(CommunicationsResponder::new(
                    comms,
                    Arc::new(backend),
                    Arc::new(HubAnswerLedger::new(Arc::clone(pool), machine_id)),
                    Arc::clone(pool),
                    Uuid::new_v4(),
                ));
                context.responder = responder.clone();
                Some(responder)
            }
            _ => None,
        };
        let telegram = Arc::new(telegram(context));
        let (operator, transcriber) = NativeOperator::new(
            &inputs,
            view.clone(),
            sender.clone(),
            operator,
            files_home,
            &config,
        );
        let answers = match inputs.actions {
            CommsActions::Supplied(actions) => Answers::Supplied(actions),
            CommsActions::Native(wakes) => Answers::native(
                NativeActions::new(
                    Arc::clone(&inputs.pool),
                    inputs.machine_id,
                    view.clone(),
                    Arc::clone(&telegram),
                    operator.clone(),
                    responder.clone(),
                    wakes,
                ),
                Arc::clone(&telegram),
                Arc::clone(&events),
            ),
        };
        let store = Arc::new(HubInboundStore::new(
            Arc::clone(&inputs.pool),
            inputs.machine_id,
            answers,
            Arc::clone(&telegram),
            operator.clone(),
            responder.clone(),
            threads,
        ));
        let adapter_config = config.clone();
        let transcript_config = config.clone();
        let inbound =
            PreparedComms::new(files_home, store.clone(), view.clone(), config, transcriber)?;
        operator.bind_sink(&inbound.0);
        // A factory already bound to another sink fails the composition (amendment 11).
        inputs
            .adapters
            .bind_sink(inbound.0.clone())
            .map_err(|error| -> SinkError { error.to_string().into() })?;
        let policy = RetryPolicy::default();
        let polling = Arc::new(PollingManager::new(
            inbound.0.clone(),
            DEFAULT_POLL_INTERVAL,
            policy,
        ));
        let runtime = Arc::new(ChannelRuntime::new_with_limiter(
            Arc::clone(&inputs.pool),
            Arc::new(StoreAdapterFactory {
                adapters: inputs.adapters,
                secrets: inputs.secrets,
                config: adapter_config,
                operator: operator.clone(),
            }),
            Arc::new(PreparedSecrets::default()),
            policy,
            polling,
            Arc::clone(&limiter),
        ));
        view.bind(&runtime)?;
        let transcript = Arc::new(transcript::NativeTranscriptMirror::new(
            inputs.pool,
            inputs.machine_id,
            Arc::clone(&runtime),
            operator.transcript_bindings(),
            (limiter, sender.sends()),
            transcript_config,
            events,
        ));
        Ok(Some(Self {
            sender,
            inbound,
            runtime,
            store,
            telegram,
            operator,
            responder,
            transcript,
        }))
    }

    /// Composes the native owner with the decision locks supplied by its owner.
    pub fn compose_with_decision_locks(
        native_owner: bool,
        files_home: &Path,
        config: watch::Receiver<ConfigEpoch>,
        inputs: NativeCommsInputs,
        decision_locks: Arc<DecisionLocks>,
    ) -> Result<Option<Self>, SinkError> {
        Self::compose_inner(
            native_owner,
            files_home,
            config,
            inputs,
            Default::default(),
            Some(decision_locks),
        )
    }

    /// The inbound sink prepared with the configured file root.
    pub fn inbound(&self) -> &HubInboundSink {
        self.inbound.inbound()
    }

    /// The same composed sink, shared, for webhook ingress.
    pub fn sink(&self) -> Arc<dyn gobby_comms::polling::InboundSink> {
        self.inbound.0.clone()
    }

    /// The single active-channel registry and lifecycle owner for the daemon's composed sink.
    pub fn runtime(&self) -> &ChannelRuntime {
        &self.runtime
    }

    /// Returns the native sender composed with this channel runtime.
    pub fn sender(&self) -> &NativeSend {
        &self.sender
    }

    /// The provider webhook router, unmounted: `providers` must be this activation's factory.
    pub fn webhook_router(
        &self,
        providers: &Arc<providers::ProviderAdapters>,
        config: watch::Receiver<ConfigEpoch>,
        clock: fn() -> std::time::SystemTime,
    ) -> axum::Router {
        let keys = Arc::new(providers::LiveTeamsKeys::default());
        ingress::compose_ingress(self, providers, self.sink(), config, keys, clock)
    }

    /// The question port that GREEN 5293 binds to the native owner.
    pub fn question_comms(&self) -> Option<&dyn gobby_comms::telegram_questions::QuestionComms> {
        Some(self.telegram.as_ref())
    }

    /// The controller that asks a terminal session's questions; `None` for supplied actions.
    pub fn telegram_questions(
        &self,
    ) -> Option<Arc<gobby_comms::telegram_questions::TelegramQuestionController>> {
        self.store.questions()
    }

    /// Answers ordinary senders with chat turns; `None` without a chat runtime. The daemon gives
    /// it each lease with `bind_lease`, and ends its turns with `lose_lease`.
    pub fn responder(&self) -> Option<&CommunicationsResponder> {
        self.responder.as_deref()
    }

    /// The decision port that GREEN 5293 binds to the native owner.
    pub fn decision_publisher(
        &self,
    ) -> Option<&dyn gobby_comms::telegram_decisions::DecisionPublisher> {
        Some(self.telegram.publisher())
    }

    /// Takes committed session status effects, to deliver what waits for a resumed session and
    /// to reconcile the operator targets an ended one held. Call it on the daemon's runtime.
    pub fn status_listener(&self) -> StatusSink {
        self.operator.status_listener()
    }

    /// Last observed platform thread for this channel and session.
    pub fn platform_thread(&self, channel: Uuid, session: Uuid) -> Option<String> {
        self.store.platform_thread(channel, session)
    }
}

#[derive(Default)]
struct RuntimeView(OnceLock<Weak<ChannelRuntime>>);

impl RuntimeView {
    fn bind(&self, runtime: &Arc<ChannelRuntime>) -> Result<(), SinkError> {
        self.0
            .set(Arc::downgrade(runtime))
            .map_err(|_| "communications runtime already bound".into())
    }
}

impl ActiveChannels for RuntimeView {
    fn active_channel(&self, name: &str) -> Option<ActiveChannel> {
        self.0.get()?.upgrade()?.active_channel(name)
    }

    fn active_channels(&self) -> Vec<ActiveChannel> {
        self.0
            .get()
            .and_then(Weak::upgrade)
            .map_or_else(Vec::new, |runtime| runtime.active_channels())
    }
}

struct StoreAdapterFactory {
    adapters: Arc<dyn AdapterFactory>,
    secrets: Arc<SecretStore>,
    config: watch::Receiver<ConfigEpoch>,
    operator: Arc<NativeOperator>,
}

#[derive(Default)]
struct PreparedSecrets(HashMap<String, String>);

impl SecretLookup for PreparedSecrets {
    fn resolve(&self, name: &str) -> Option<String> {
        self.0.get(name).cloned()
    }
}

impl AdapterFactory for StoreAdapterFactory {
    fn adapter(&self, channel_type: &str) -> Option<Arc<dyn ChannelAdapter>> {
        if channel_type == "telegram" {
            return Some(self.operator.telegram_adapter(self.adapters.as_ref()));
        }
        self.adapters.adapter(channel_type)
    }

    fn published<'a>(&'a self, channel: &'a ChannelConfig) -> BoxFut<'a, ()> {
        Box::pin(async move {
            self.operator.restore_and_reconcile(channel).await;
            self.adapters.published(channel).await;
        })
    }

    fn runner(
        &self,
        adapter: &Arc<dyn ChannelAdapter>,
        channel: &ChannelConfig,
        gate: &Arc<Gate>,
    ) -> Option<BoxFut<'static, ()>> {
        if channel.channel_type == "telegram" {
            return None;
        }
        self.adapters.runner(adapter, channel, gate)
    }

    fn bind_sink(&self, sink: Arc<dyn InboundSink>) -> Result<(), AdapterError> {
        self.adapters.bind_sink(sink)
    }

    fn webhook_base_url(&self) -> String {
        self.config
            .borrow()
            .active_values
            .get(BASE_URL_KEY)
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_owned()
    }

    fn connect<'a>(
        &'a self,
        adapter: &'a dyn ChannelAdapter,
        channel: &'a ChannelConfig,
        _secrets: &'a dyn SecretLookup,
    ) -> AdapterCall<'a, ()> {
        Box::pin(async move {
            let mut resolved = PreparedSecrets::default();
            for name in self.adapters.credential_names(channel) {
                if resolved.0.contains_key(name) {
                    continue;
                }
                let Some(value) = self.secrets.secret(name).await.map_err(|_| {
                    AdapterError::Transient("communications credential storage unavailable".into())
                })?
                else {
                    return Err(AdapterError::Config(
                        "required communications credential is missing".into(),
                    ));
                };
                if value.is_empty() {
                    let empty = "a stored communications credential is empty";
                    return Err(AdapterError::Config(empty.into()));
                }
                resolved.0.insert(name.to_owned(), value);
            }
            match channel.channel_type.as_str() {
                "telegram" => adapter.connect_native(channel, &resolved).await,
                // Twilio signs the public URL: the trusted base is read here, at connect,
                // never from the stored config.
                "sms" => {
                    let mut selected = channel.clone();
                    let base = self.webhook_base_url();
                    selected.config_json.remove(WEBHOOK_BASE_URL);
                    if !base.is_empty() {
                        selected
                            .config_json
                            .insert(WEBHOOK_BASE_URL.into(), base.into());
                    }
                    self.adapters.connect(adapter, &selected, &resolved).await
                }
                _ => self.adapters.connect(adapter, channel, &resolved).await,
            }
        })
    }
}
