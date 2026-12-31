//! Isolated hub, credential store and loopback composition for the provider suite.

use std::net::SocketAddr;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use axum::Router;
use gobby_comms::adapter::InboundMessage;
use gobby_comms::inbound::files::StoredInboundAttachment;
use gobby_comms::inbound::{
    AppliedQuestion, InboundCall, InboundComms, InboundIdentity, OperatorQuestionClaim,
    OperatorQuestionFeedback, OperatorTarget, QuestionRoute,
};
use gobby_comms::model::{ChannelConfig, CommsMessage};
use gobby_comms::polling::{InboundSink, SinkError};
use gobby_comms::store::StoreError;
use gobby_comms::teams_webhook::TeamsKeySource;
use gobby_comms::telegram_actions::{ActionSession, OperatorConversation};
use gobby_core::family::ConfigEpoch;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::BoxFut;
use gobby_daemon::comms_activation::ingress::compose_ingress;
use gobby_daemon::comms_activation::providers::{LoopbackEndpoints, ProviderAdapters};
use gobby_daemon::comms_activation::{
    CommsActions, CommsActivation, NativeCommsInputs, OperatorIoInputs,
};
use gobby_runtime::secrets::SecretStore;
use gobby_test_support::database::RunDatabase;
use serde_json::{Map, Value, json};
use tokio::net::TcpListener;
use tokio::sync::{Notify, watch};
use uuid::Uuid;

/// The bound on every wait in this suite.
pub(crate) const WAIT: Duration = Duration::from_secs(10);

/// The injected ingress clock, in whole seconds since the epoch; zero reads wall time.
static CLOCK: AtomicU64 = AtomicU64::new(0);

/// Pins the ingress clock. Each nextest row runs in its own process.
pub(super) fn set_clock(at: SystemTime) {
    let seconds = at
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    CLOCK.store(seconds, Ordering::SeqCst);
}

/// The ingress clock passed to the router.
pub(super) fn clock() -> SystemTime {
    match CLOCK.load(Ordering::SeqCst) {
        0 => SystemTime::now(),
        seconds => UNIX_EPOCH + Duration::from_secs(seconds),
    }
}

/// What a composed rig needs beyond the hub: the provider fakes, the trusted webhook base
/// and, for Telegram rows, the operator's adapter builder.
#[derive(Default)]
pub(crate) struct RigOptions {
    pub(super) endpoints: LoopbackEndpoints,
    pub(super) base_url: Option<String>,
    pub(super) operator: Option<OperatorIoInputs>,
}

/// One native composition over the isolated hub with `ProviderAdapters::for_loopback`.
pub(crate) struct Rig {
    pub(crate) activation: CommsActivation,
    pub(super) providers: Arc<ProviderAdapters>,
    pub(super) pool: Arc<Pool>,
    pub(super) secrets: Arc<SecretStore>,
    pub(super) machine_id: Uuid,
    config: watch::Sender<ConfigEpoch>,
    home: tempfile::TempDir,
    _database: RunDatabase,
}

impl Rig {
    pub(crate) fn compose(options: RigOptions) -> Result<Self> {
        let database = crate::fixture_database::ready_database().context("isolated A6 hub")?;
        let pool = Arc::new(Pool::build(
            database.url(),
            PoolSettings {
                max_size: 4,
                application_name: "gobby-gdaemon-comms-providers-test".into(),
                acquire_timeout: WAIT,
            },
        )?);
        let home = tempfile::tempdir()?;
        private_dir(&home.path().join("comms_attachments"))?;
        let (config, receiver) = watch::channel(epoch(options.base_url.as_deref()));
        let secrets = Arc::new(SecretStore::new(pool.clone(), home.path().to_owned()));
        let providers = Arc::new(
            ProviderAdapters::for_loopback(options.endpoints)
                .map_err(|error| anyhow::anyhow!("loopback providers: {error}"))?
                .with_teams_storage(pool.clone(), secrets.clone()),
        );
        let machine_id = Uuid::new_v4();
        let inputs = NativeCommsInputs {
            pool: pool.clone(),
            machine_id,
            actions: CommsActions::Supplied(Arc::new(Actions)),
            adapters: providers.clone(),
            secrets: secrets.clone(),
        };
        let operator = options.operator.unwrap_or(OperatorIoInputs {
            stt_engine: None,
            chat_backend: None,
            telegram_reply_speech: None,
            publisher: None,
            transcript_roots: Vec::new(),
            telegram_adapter: None,
        });
        let activation = CommsActivation::compose_with_operator_io(
            true,
            home.path(),
            receiver,
            inputs,
            operator,
        )
        .map_err(|error| anyhow::anyhow!("native composition failed: {error}"))?
        .context("native owner enabled for the isolated fixture")?;
        Ok(Self {
            activation,
            providers,
            pool,
            secrets,
            machine_id,
            config,
            home,
            _database: database,
        })
    }

    /// Reopen the communications owner and adapter factory over the same durable state.
    pub(super) fn reopen_activation(
        &self,
        endpoints: LoopbackEndpoints,
    ) -> Result<CommsActivation> {
        let adapters = ProviderAdapters::for_loopback(endpoints)
            .map_err(|error| anyhow::anyhow!("loopback providers: {error}"))?
            .with_teams_storage(self.pool.clone(), self.secrets.clone());
        CommsActivation::compose(
            true,
            self.home.path(),
            self.config.subscribe(),
            NativeCommsInputs {
                pool: self.pool.clone(),
                machine_id: self.machine_id,
                actions: CommsActions::Supplied(Arc::new(Actions)),
                adapters: Arc::new(adapters),
                secrets: self.secrets.clone(),
            },
        )
        .map_err(|error| anyhow::anyhow!("reopened native composition failed: {error}"))?
        .context("native owner enabled for the reopened fixture")
    }

    /// Stores (or rotates) a synthetic credential under `name`.
    pub(crate) async fn seed_secret(&self, name: &str, value: &str) -> Result<()> {
        self.secrets
            .set_in(name, value, "integration", None, None)
            .await
            .map_err(|error| anyhow::anyhow!("seed secret {name}: {error}"))
    }

    /// Writes the channel row, its `webhook_secret` included.
    pub(super) async fn seed_channel(&self, channel: &ChannelConfig) -> Result<()> {
        let connection = self.pool.get().await?;
        connection
            .execute(
                "INSERT INTO comms_channels \
                 (id, channel_type, name, enabled, config_json, webhook_secret) \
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

    /// Publishes a new trusted webhook base without reactivating any channel.
    pub(super) fn set_base_url(&self, base: &str) {
        self.config.send_replace(epoch(Some(base)));
    }

    /// The composed router with the production Teams key source.
    pub(super) fn router(&self) -> Router {
        self.activation
            .webhook_router(&self.providers, self.config.subscribe(), clock)
    }

    /// The same composition with a test key source, over the composed real sink.
    pub(super) fn router_with_keys(&self, keys: Arc<dyn TeamsKeySource>) -> Router {
        self.router_with_sink(keys, self.activation.sink())
    }

    /// The same composition with a test key source and a test sink (the Q2 witness).
    pub(super) fn router_with_sink(
        &self,
        keys: Arc<dyn TeamsKeySource>,
        sink: Arc<dyn InboundSink>,
    ) -> Router {
        compose_ingress(
            &self.activation,
            &self.providers,
            sink,
            self.config.subscribe(),
            keys,
            clock,
        )
    }

    /// Serves `router` on a loopback port for the rest of the test.
    pub(super) async fn serve(router: Router) -> Result<SocketAddr> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        Ok(address)
    }

    /// Every stored message of `channel_id`, oldest first, as JSON rows.
    pub(super) async fn stored(&self, channel_id: Uuid) -> Result<Vec<Value>> {
        let connection = self.pool.get().await?;
        let rows = connection
            .query(
                "SELECT to_jsonb(m) FROM comms_messages AS m WHERE channel_id = $1 \
                 ORDER BY created_at, id",
                &[&channel_id],
            )
            .await?;
        Ok(rows.iter().map(|row| row.get(0)).collect())
    }
}

fn epoch(base_url: Option<&str>) -> ConfigEpoch {
    let mut values = Map::from_iter([("communications.auto_create_sessions".into(), json!(false))]);
    if let Some(base) = base_url {
        values.insert(
            gobby_comms::webhook_ingress::BASE_URL_KEY.into(),
            json!(base),
        );
    }
    ConfigEpoch {
        revision: 1,
        active_values: Arc::new(values),
    }
}

fn private_dir(path: &Path) -> Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new().mode(0o700).create(path)?;
    Ok(())
}

/// A channel row with `config_json` taken from `config`, which must be an object.
pub(crate) fn channel(name: &str, channel_type: &str, config: Value) -> ChannelConfig {
    let Value::Object(config_json) = config else {
        panic!("channel config must be a JSON object");
    };
    ChannelConfig {
        id: Uuid::new_v4(),
        name: name.into(),
        channel_type: channel_type.into(),
        enabled: true,
        config_json,
        webhook_secret: None,
    }
}

/// The inbound action port. The composed hub store owns storage and lookup; the provider
/// rows reach only identity, thread and dispatch calls, answered here without effect.
struct Actions;

impl InboundComms for Actions {
    fn channel<'a>(&'a self, _: &'a str) -> InboundCall<'a, Option<ChannelConfig>> {
        Box::pin(async { Ok(None) })
    }
    fn bind_first_sender<'a>(&'a self, _: Uuid, _: &'a str) -> InboundCall<'a, ()> {
        Box::pin(async { Ok(()) })
    }
    fn message_by_key<'a>(
        &'a self,
        _: Uuid,
        _: &'a str,
        _: &'a str,
    ) -> InboundCall<'a, Option<CommsMessage>> {
        Box::pin(async { Ok(None) })
    }
    fn outbound_reply<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
        _: &'a str,
    ) -> InboundCall<'a, Option<CommsMessage>> {
        Box::pin(async { Ok(None) })
    }
    fn identity<'a>(&'a self, _: Uuid, _: &'a str) -> InboundCall<'a, Option<InboundIdentity>> {
        Box::pin(async { Ok(None) })
    }
    fn upsert_identity(&self, _: InboundIdentity, _: bool) -> InboundCall<'_, Uuid> {
        Box::pin(async { Ok(Uuid::new_v4()) })
    }
    fn session(&self, _: Uuid) -> InboundCall<'_, Option<ActionSession>> {
        Box::pin(async { Ok(None) })
    }
    fn register_session<'a>(&'a self, _: &'a str) -> InboundCall<'a, Uuid> {
        unreachable!("session creation is off")
    }
    fn attached_session<'a>(&'a self, _: Uuid, _: &'a str) -> InboundCall<'a, Option<Uuid>> {
        Box::pin(async { Ok(None) })
    }
    fn track_thread<'a>(&'a self, _: Uuid, _: Uuid, _: &'a str) -> InboundCall<'a, ()> {
        Box::pin(async { Ok(()) })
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
        _: &'a mut CommsMessage,
    ) -> InboundCall<'a, bool> {
        Box::pin(async { Ok(false) })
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
        _: &'a ChannelConfig,
        _: &'a CommsMessage,
    ) -> InboundCall<'a, bool> {
        Box::pin(async { Ok(false) })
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
        Box::pin(async { Ok(Vec::new()) })
    }
    fn get_message(&self, _: Uuid) -> InboundCall<'_, Option<CommsMessage>> {
        Box::pin(async { Ok(None) })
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
        unreachable!("no operator question")
    }
    fn claim_operator_question<'a>(
        &'a self,
        _: &'a OperatorQuestionClaim,
    ) -> InboundCall<'a, bool> {
        unreachable!("no operator question")
    }
    fn apply_operator_question<'a>(
        &'a self,
        _: &'a ChannelConfig,
        _: &'a CommsMessage,
        _: &'a OperatorQuestionClaim,
    ) -> InboundCall<'a, AppliedQuestion> {
        unreachable!("no operator question")
    }
    fn complete_operator_message(&self, _: Uuid, _: Uuid) -> InboundCall<'_, ()> {
        unreachable!("no operator question")
    }
    fn operator_question_feedback<'a>(
        &'a self,
        _: &'a ChannelConfig,
        _: &'a str,
        _: Option<&'a str>,
        _: OperatorQuestionFeedback,
    ) -> BoxFut<'a, ()> {
        unreachable!("no operator question")
    }
}

/// An in-memory sink: records each verified write, and can hold one in flight. It refuses
/// the unverified path and remembers that it was called.
#[derive(Default)]
pub(super) struct Recorder {
    pub(super) writes: Mutex<Vec<(String, Uuid, Option<String>)>>,
    pub(super) calls: AtomicU64,
    pub(super) unverified: AtomicBool,
    pub(super) held: AtomicBool,
    pub(super) entered: Notify,
    pub(super) release: Notify,
}

impl Recorder {
    pub(super) fn ids(&self) -> Vec<Option<String>> {
        let writes = self.writes.lock().expect("recorder writes");
        writes.iter().map(|(_, _, id)| id.clone()).collect()
    }
}

impl InboundSink for Recorder {
    fn handle_inbound<'a>(
        &'a self,
        _channel_name: &'a str,
        _messages: Vec<InboundMessage>,
    ) -> BoxFut<'a, Result<Vec<InboundMessage>, SinkError>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.unverified.store(true, Ordering::SeqCst);
        Box::pin(async { Err("the bound sink routes only verified writes".into()) })
    }

    fn handle_verified_inbound<'a>(
        &'a self,
        channel_name: &'a str,
        channel_id: Uuid,
        messages: Vec<InboundMessage>,
    ) -> BoxFut<'a, Result<Vec<InboundMessage>, SinkError>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            if self.held.load(Ordering::SeqCst) {
                self.entered.notify_one();
                self.release.notified().await;
            }
            let mut writes = self.writes.lock().expect("recorder writes");
            for message in &messages {
                writes.push((
                    channel_name.to_owned(),
                    channel_id,
                    message.platform_message_id.clone(),
                ));
            }
            Ok(messages)
        })
    }

    fn idle<'a>(&'a self, _channel_name: &'a str) -> BoxFut<'a, Result<(), SinkError>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Ok(()) })
    }

    fn idle_verified<'a>(
        &'a self,
        _channel_name: &'a str,
        _channel_id: Uuid,
    ) -> BoxFut<'a, Result<(), SinkError>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Ok(()) })
    }
}
