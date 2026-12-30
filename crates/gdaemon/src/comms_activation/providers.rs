//! Slack, Teams, SMS, Discord and email adapters composed for the native communications owner.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak};
use std::time::{Duration, SystemTime};

use gobby_comms::adapter::{
    AdapterCall, AdapterError, ChannelAdapter, FetchedAttachment, InboundAttachment,
    InboundDelivery, InboundMessage, OutboundAttachment, OutboundMessage, RateLimitSink,
    SecretLookup,
};
use gobby_comms::discord::DiscordAdapter;
use gobby_comms::email::EmailAdapter;
use gobby_comms::model::ChannelConfig;
use gobby_comms::platform_http::PlatformHttp;
use gobby_comms::polling::{InboundSink, SinkError};
use gobby_comms::runtime::{AdapterFactory, Gate, gateway_scope};
use gobby_comms::slack::SlackAdapter;
use gobby_comms::sms::SmsAdapter;
use gobby_comms::teams::{TeamsAdapter, TeamsRouteStore};
use gobby_comms::teams_webhook::{TEAMS_KEYS_COOLDOWN, TEAMS_KEYS_URL, TeamsKeySource};
use gobby_comms::webhook_ingress::VerifiedTeamsDelivery;
use gobby_core::family::ConfigEpoch;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_runtime::secrets::SecretStore;
use reqwest::{Method, Url};
use serde_json::Value;
use tokio::sync::Mutex as AsyncMutex;
use tokio::sync::{Semaphore, watch};
use tokio::time::Instant;
use uuid::Uuid;

pub(super) const SECRET: &str = "$secret:";
const STORE_ONLY: &str = "communications credentials must be store references";
/// The two refusals of a missing credential. Channel answers name them `credentials`.
pub const UNRESOLVED: &str = "a referenced communications credential did not resolve";
pub const EMPTY: &str = "a referenced communications credential is empty";
const NOT_A_GENERATION: &str = "adapter is not a provider generation";
const RETIRED: &str = "channel generation retired";
const UNBOUND: &str = "communications sink is not bound";
const WRITE_LOST: &str = "the admitted gateway write ended without a result";
const KEYS_UNAVAILABLE: &str = "Teams signing keys are unavailable";
/// The key source's own deadline, below the verifier's `TEAMS_KEYS_TIMEOUT`.
const KEYS_DEADLINE: Duration = Duration::from_secs(4);

/// Loopback Teams origins: OAuth, the connector, and the verified service root.
#[derive(Clone, Debug)]
pub struct TeamsLoopback {
    pub oauth: SocketAddr,
    pub connector: SocketAddr,
    pub service_root: String,
}

/// Loopback Discord origins: REST and the gateway.
#[derive(Clone, Copy, Debug)]
pub struct DiscordLoopback {
    pub rest: SocketAddr,
    pub gateway: SocketAddr,
}

/// Loopback origins for test fakes. A provider left `None` builds no adapter, except email,
/// which then keeps its production token exchange.
#[derive(Clone, Debug, Default)]
pub struct LoopbackEndpoints {
    pub email_token: Option<SocketAddr>,
    pub slack_api: Option<String>,
    pub slack_upload: Option<String>,
    pub teams: Option<TeamsLoopback>,
    pub sms: Option<SocketAddr>,
    pub discord: Option<DiscordLoopback>,
}

type Reservations = Mutex<HashMap<String, Vec<(Uuid, u64)>>>;
type KeysWindow = Option<(Instant, watch::Receiver<Option<Option<Value>>>)>;

/// The provider adapter factory: one generation `Instance` per activation.
pub struct ProviderAdapters {
    loopback: Option<LoopbackEndpoints>,
    config: watch::Receiver<ConfigEpoch>,
    teams_storage: Option<TeamsStorage>,
    serial: AtomicU64,
    /// Each live `Instance` by address; a `Weak` keeps the address from reuse while recorded.
    instances: Mutex<HashMap<usize, Weak<Instance>>>,
    /// Each live `Instance` by serial: a generation key resolves directly, with no scan.
    serials: Mutex<HashMap<u64, Weak<Instance>>>,
    /// Teams app ID to its holders `(channel ID, serial)`: one channel ID at most.
    reservations: Arc<Reservations>,
    sink: Arc<OnceLock<Arc<dyn InboundSink>>>,
}

impl ProviderAdapters {
    /// Adapters at their production origins, reading live settings from `config`.
    pub fn new(
        config: watch::Receiver<ConfigEpoch>,
        pool: Arc<Pool>,
        secrets: Arc<SecretStore>,
    ) -> Self {
        Self::unbound(config).with_teams_storage(pool, secrets)
    }

    fn unbound(config: watch::Receiver<ConfigEpoch>) -> Self {
        Self {
            loopback: None,
            config,
            teams_storage: None,
            serial: AtomicU64::default(),
            instances: Mutex::default(),
            serials: Mutex::default(),
            reservations: Arc::default(),
            sink: Arc::default(),
        }
    }

    /// Attaches the native route owner to a loopback provider fixture.
    pub fn with_teams_storage(mut self, pool: Arc<Pool>, secrets: Arc<SecretStore>) -> Self {
        self.teams_storage = Some(TeamsStorage { pool, secrets });
        self
    }

    /// Adapters whose every fixed origin is a loopback fake, over default settings. Email's
    /// hosts are the channel's own, except a token exchange sent to `email_token`.
    pub fn for_loopback(endpoints: LoopbackEndpoints) -> Result<Self, AdapterError> {
        let (_, config) = watch::channel(ConfigEpoch::unpublished());
        let adapters = Self {
            loopback: Some(endpoints),
            ..Self::unbound(config)
        };
        for kind in ["slack", "teams", "sms", "discord", "email"] {
            adapters.provider(kind)?;
        }
        Ok(adapters)
    }

    /// Binds, once, the sink that the Discord runner forwards admitted gateway writes to.
    /// Composition binds the real sink; a later bind is refused and keeps the first.
    pub fn bind_sink(&self, sink: Arc<dyn InboundSink>) -> Result<(), AdapterError> {
        self.sink
            .set(sink)
            .map_err(|_| AdapterError::Config("the provider sink is already bound".into()))
    }

    fn provider(&self, kind: &str) -> Result<Option<Provider>, AdapterError> {
        if kind == "email" {
            let config = self.config.clone();
            let token = self.loopback.as_ref().and_then(|local| local.email_token);
            let email = match token {
                Some(token) => EmailAdapter::for_loopback(config, token)?,
                None => EmailAdapter::new(config),
            };
            return Ok(Some(Provider::Email(email)));
        }
        let Some(local) = &self.loopback else {
            return Ok(match kind {
                "slack" => Some(Provider::Slack(SlackAdapter::new())),
                "teams" => Some(Provider::Teams(TeamsAdapter::new())),
                "sms" => Some(Provider::Sms(SmsAdapter::new())),
                "discord" => Some(Provider::Discord(DiscordAdapter::new())),
                _ => None,
            });
        };
        let (upload, teams) = (local.slack_upload.as_deref(), &local.teams);
        let at = (kind, &local.slack_api, teams, local.sms, local.discord);
        let provider = match at {
            ("slack", Some(api), ..) => Provider::Slack(SlackAdapter::for_loopback(api, upload)?),
            ("teams", _, Some(t), ..) => Provider::Teams(TeamsAdapter::for_loopback(
                t.oauth,
                t.connector,
                &t.service_root,
            )?),
            ("sms", _, _, Some(sms), _) => Provider::Sms(SmsAdapter::with_loopback(sms)?),
            ("discord", .., Some(d)) => {
                Provider::Discord(DiscordAdapter::with_loopback_gateway(d.rest, d.gateway)?)
            }
            _ => return Ok(None),
        };
        Ok(Some(provider))
    }

    /// The generation behind `adapter`, when this factory built it and it is alive.
    pub(crate) fn instance_of(&self, adapter: &dyn ChannelAdapter) -> Option<Arc<Instance>> {
        lock(&self.instances).get(&address(adapter))?.upgrade()
    }

    /// The live generation with this serial.
    pub(crate) fn by_serial(&self, serial: u64) -> Option<Arc<Instance>> {
        lock(&self.serials).get(&serial)?.upgrade()
    }

    fn reserve(&self, app: &str, channel_id: Uuid, serial: u64) -> Result<(), AdapterError> {
        let mut reservations = lock(&self.reservations);
        let holders = reservations.entry(app.to_owned()).or_default();
        if holders.iter().any(|(holder, _)| *holder != channel_id) {
            return Err(AdapterError::Config(
                "Teams app ID is held by another channel".into(),
            ));
        }
        holders.push((channel_id, serial));
        Ok(())
    }
}

impl AdapterFactory for ProviderAdapters {
    fn adapter(&self, channel_type: &str) -> Option<Arc<dyn ChannelAdapter>> {
        let provider = self.provider(channel_type).ok().flatten()?;
        let instance = Arc::new(Instance {
            serial: self.serial.fetch_add(1, Ordering::Relaxed) + 1,
            provider,
            admitted: Mutex::default(),
            reservations: Arc::clone(&self.reservations),
            teams_observations: AsyncMutex::default(),
        });
        let mut instances = lock(&self.instances);
        instances.retain(|_, recorded| recorded.strong_count() > 0);
        instances.insert(address(instance.as_ref()), Arc::downgrade(&instance));
        let mut serials = lock(&self.serials);
        serials.retain(|_, recorded| recorded.strong_count() > 0);
        serials.insert(instance.serial, Arc::downgrade(&instance));
        Some(instance)
    }

    fn credential_names<'a>(&self, channel: &'a ChannelConfig) -> Vec<&'a str> {
        references(channel)
            .into_iter()
            .map(|(_, name)| name)
            .collect()
    }

    fn connect<'a>(
        &'a self,
        adapter: &'a dyn ChannelAdapter,
        channel: &'a ChannelConfig,
        secrets: &'a dyn SecretLookup,
    ) -> AdapterCall<'a, ()> {
        Box::pin(async move {
            let instance = self
                .instance_of(adapter)
                .ok_or_else(|| AdapterError::Config(NOT_A_GENERATION.into()))?;
            store_only(channel)?;
            let mut values = HashMap::new();
            for (key, name) in references(channel) {
                // Every present setting must resolve to a value, `webhook_secret` included.
                let value = secrets.resolve(name).ok_or(UNRESOLVED);
                let value =
                    value.and_then(|value| (!value.is_empty()).then_some(value).ok_or(EMPTY));
                values.insert(
                    key.to_owned(),
                    value.map_err(|text| AdapterError::Config(text.into()))?,
                );
            }
            let sms_url = match channel.channel_type.as_str() {
                "sms" => Some(admitted_url(channel)?),
                _ => None,
            };
            let routes = match (&instance.provider, &self.teams_storage) {
                (Provider::Teams(_), Some(storage)) => {
                    Some(storage.routes(channel, secrets).await?)
                }
                _ => None,
            };
            let teams_app = if channel.channel_type == "teams" {
                let app = values
                    .get("app_id")
                    .cloned()
                    .ok_or_else(|| AdapterError::Config("Teams app ID is required".into()))?;
                self.reserve(&app, channel.id, instance.serial)?;
                Some((channel.id, app))
            } else {
                None
            };
            *lock(&instance.admitted) = Admitted {
                values,
                sms_url,
                teams_app,
            };
            let connected = match (&instance.provider, routes) {
                (Provider::Teams(adapter), Some(routes)) => {
                    adapter.connect_with_routes(channel, secrets, routes).await
                }
                _ => instance.inner().connect(channel, secrets).await,
            };
            if connected.is_err() {
                instance.release();
            }
            connected
        })
    }

    fn runner(
        &self,
        adapter: &Arc<dyn ChannelAdapter>,
        channel: &ChannelConfig,
        gate: &Arc<Gate>,
    ) -> Option<BoxFut<'static, ()>> {
        let instance = self.instance_of(adapter.as_ref())?;
        if !matches!(instance.provider, Provider::Discord(_)) {
            return None;
        }
        let bound = BoundSink {
            name: channel.name.clone(),
            channel_id: channel.id,
            gate: Arc::clone(gate),
            sink: Arc::clone(&self.sink),
            slot: Arc::new(Semaphore::new(1)),
        };
        Some(Box::pin(gateway_scope(Arc::clone(gate), async move {
            if let Provider::Discord(discord) = &instance.provider {
                // The gateway's end is its own: retirement joins this job either way.
                let _ = discord.run_gateway(&bound.name, &bound).await;
            }
        })))
    }

    fn bind_sink(&self, sink: Arc<dyn InboundSink>) -> Result<(), AdapterError> {
        ProviderAdapters::bind_sink(self, sink)
    }
}

/// The credential settings of each type, resolved from the store only.
pub(super) fn credential_keys(channel_type: &str) -> &'static [&'static str] {
    match channel_type {
        "slack" => &["bot_token", "signing_secret"],
        "teams" => &["app_id", "app_password"],
        "sms" => &["auth_token"],
        "discord" => &["bot_token"],
        "telegram" => &["bot_token", "proxy_url"],
        "email" => &[
            "password",
            "oauth2_client_id",
            "oauth2_client_secret",
            "oauth2_refresh_token",
        ],
        _ => &[],
    }
}

/// Each `(setting, store name)` the channel references, `webhook_secret` included.
pub(super) fn references(channel: &ChannelConfig) -> Vec<(&'static str, &str)> {
    let mut names = Vec::new();
    let setting = |key: &str| channel.config_json.get(key).and_then(Value::as_str);
    for key in credential_keys(&channel.channel_type) {
        match (setting(key), channel.channel_type.as_str(), *key) {
            (Some(value), ..) => names.extend(value.strip_prefix(SECRET).map(|name| (*key, name))),
            (None, "discord", _) => names.push((*key, "DISCORD_BOT_TOKEN")),
            (None, "email", "password") if setting("auth_method") != Some("oauth2") => {
                names.push((*key, "EMAIL_PASSWORD"));
            }
            _ => {}
        }
    }
    let hook = channel.webhook_secret.as_deref();
    let hook = hook.and_then(|value| value.strip_prefix(SECRET));
    names.extend(hook.map(|name| ("webhook_secret", name)));
    names.retain(|(_, name)| !name.is_empty());
    names
}

/// Refuses an A6 credential setting, or a `webhook_secret`, that is not a store reference.
fn store_only(channel: &ChannelConfig) -> Result<(), AdapterError> {
    let reference = |value: Option<&str>| {
        value
            .and_then(|value| value.strip_prefix(SECRET))
            .is_some_and(|name| !name.is_empty())
    };
    let settings = credential_keys(&channel.channel_type)
        .iter()
        .filter_map(|key| channel.config_json.get(*key))
        .map(Value::as_str);
    let hook = channel.webhook_secret.as_deref().map(Some);
    if channel.channel_type == "telegram" || settings.chain(hook).all(reference) {
        Ok(())
    } else {
        Err(AdapterError::Config(STORE_ONLY.into()))
    }
}

/// The Twilio URL: the channel's `webhook_url`, else the configured base plus the path.
fn admitted_url(channel: &ChannelConfig) -> Result<String, AdapterError> {
    let text = |key: &str| {
        let value = channel.config_json.get(key).and_then(Value::as_str);
        value.filter(|value| !value.is_empty())
    };
    let url = match (text("webhook_url"), text("webhook_base_url")) {
        (Some(url), _) => url.to_owned(),
        (None, Some(base)) => format!(
            "{}/api/comms/webhooks/{}",
            base.trim_end_matches('/'),
            channel.name
        ),
        (None, None) => String::new(),
    };
    let usable = Url::parse(&url).is_ok_and(|parsed| {
        matches!(parsed.scheme(), "http" | "https")
            && parsed.host_str().is_some_and(|host| !host.is_empty())
            && parsed.username().is_empty()
            && parsed.password().is_none()
            && parsed.fragment().is_none()
    });
    if usable {
        Ok(url)
    } else {
        Err(AdapterError::Config(
            "Twilio needs an absolute public webhook URL".into(),
        ))
    }
}

enum Provider {
    Slack(SlackAdapter),
    Teams(TeamsAdapter),
    Sms(SmsAdapter),
    Discord(DiscordAdapter),
    Email(EmailAdapter),
}

struct TeamsStorage {
    pool: Arc<Pool>,
    secrets: Arc<SecretStore>,
}

impl TeamsStorage {
    async fn routes(
        &self,
        channel: &ChannelConfig,
        admitted: &dyn SecretLookup,
    ) -> Result<TeamsRouteStore, AdapterError> {
        let app = self.revision(channel, "app_id", admitted).await?;
        let password = self.revision(channel, "app_password", admitted).await?;
        TeamsRouteStore::new(Arc::clone(&self.pool), channel, app, password).await
    }

    async fn revision(
        &self,
        channel: &ChannelConfig,
        key: &str,
        admitted: &dyn SecretLookup,
    ) -> Result<(Uuid, SystemTime), AdapterError> {
        let name = channel
            .config_json
            .get(key)
            .and_then(Value::as_str)
            .and_then(|reference| reference.strip_prefix(SECRET))
            .ok_or_else(|| AdapterError::Config("Teams credential reference is missing".into()))?;
        let current = self
            .secrets
            .versioned_global_secret(name)
            .await
            .map_err(|_| AdapterError::Transient("Teams credential storage unavailable".into()))?
            .ok_or_else(|| AdapterError::Config(UNRESOLVED.into()))?;
        if admitted.resolve(name).as_deref() != Some(current.value.as_str()) {
            return Err(AdapterError::Config(
                "Teams credentials have changed".into(),
            ));
        }
        Ok((current.id, current.updated_at))
    }
}

#[derive(Default)]
struct Admitted {
    values: HashMap<String, String>,
    sms_url: Option<String>,
    teams_app: Option<(Uuid, String)>,
}

/// One activation's provider adapter and the values it was admitted with.
pub(crate) struct Instance {
    serial: u64,
    provider: Provider,
    admitted: Mutex<Admitted>,
    reservations: Arc<Reservations>,
    pub(super) teams_observations: AsyncMutex<()>,
}

impl Instance {
    fn inner(&self) -> &dyn ChannelAdapter {
        match &self.provider {
            Provider::Slack(adapter) => adapter,
            Provider::Teams(adapter) => adapter,
            Provider::Sms(adapter) => adapter,
            Provider::Discord(adapter) => adapter,
            Provider::Email(adapter) => adapter,
        }
    }

    /// The value this generation admitted for `key`.
    pub(crate) fn value(&self, key: &str) -> Option<String> {
        lock(&self.admitted).values.get(key).cloned()
    }

    /// `config` with each credential reference bound to this generation's admitted values,
    /// and the admitted Twilio URL.
    pub(crate) fn overlay(&self, config: &ChannelConfig) -> ChannelConfig {
        let mut config = config.clone();
        let reference = |key: &str| format!("{SECRET}generation/{}/{key}", self.serial);
        for key in credential_keys(&config.channel_type) {
            if config.config_json.contains_key(*key) {
                config
                    .config_json
                    .insert((*key).into(), reference(key).into());
            }
        }
        if config.webhook_secret.is_some() {
            config.webhook_secret = Some(reference("webhook_secret"));
        }
        if let Some(url) = lock(&self.admitted).sms_url.clone() {
            config.config_json.insert("webhook_url".into(), url.into());
        }
        config
    }

    /// Releases this generation's Teams reservation, never another's.
    fn release(&self) {
        let Some((channel_id, app)) = lock(&self.admitted).teams_app.take() else {
            return;
        };
        let mut reservations = lock(&self.reservations);
        if let Some(holders) = reservations.get_mut(&app) {
            holders.retain(|holder| *holder != (channel_id, self.serial));
            if holders.is_empty() {
                reservations.remove(&app);
            }
        }
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        self.release();
    }
}

impl ChannelAdapter for Instance {
    fn bind_rate_limit(&self, sink: RateLimitSink) {
        self.inner().bind_rate_limit(sink);
    }

    fn supports_webhooks(&self) -> bool {
        self.inner().supports_webhooks()
    }

    fn supports_polling(&self) -> bool {
        self.inner().supports_polling()
    }

    fn connect<'a>(
        &'a self,
        channel: &'a ChannelConfig,
        secrets: &'a dyn SecretLookup,
    ) -> AdapterCall<'a, ()> {
        self.inner().connect(channel, secrets)
    }

    fn disconnect(&self) -> AdapterCall<'_, ()> {
        Box::pin(async move {
            let result = self.inner().disconnect().await;
            self.release();
            result
        })
    }

    fn inbound<'a>(
        &'a self,
        delivery: InboundDelivery<'a>,
    ) -> AdapterCall<'a, Vec<InboundMessage>> {
        self.inner().inbound(delivery)
    }

    fn inbound_verified_teams<'a>(
        &'a self,
        delivery: VerifiedTeamsDelivery<'a>,
    ) -> AdapterCall<'a, Vec<InboundMessage>> {
        self.inner().inbound_verified_teams(delivery)
    }

    fn acknowledge<'a>(&'a self, stored: &'a [InboundMessage]) -> AdapterCall<'a, ()> {
        self.inner().acknowledge(stored)
    }

    fn outbound<'a>(&'a self, message: &'a OutboundMessage) -> AdapterCall<'a, Option<String>> {
        self.inner().outbound(message)
    }

    fn send_attachment<'a>(
        &'a self,
        message: &'a OutboundMessage,
        attachment: &'a OutboundAttachment,
        bytes: &'a [u8],
    ) -> AdapterCall<'a, Option<String>> {
        self.inner().send_attachment(message, attachment, bytes)
    }

    fn fetch_attachment<'a>(
        &'a self,
        attachment: &'a InboundAttachment,
        into: &'a Path,
        max_bytes: u64,
    ) -> AdapterCall<'a, FetchedAttachment> {
        self.inner().fetch_attachment(attachment, into, max_bytes)
    }
}

/// The Discord gateway's sink: verified writes only, each under its generation's gate.
struct BoundSink {
    name: String,
    channel_id: Uuid,
    gate: Arc<Gate>,
    sink: Arc<OnceLock<Arc<dyn InboundSink>>>,
    /// One permit per runner, shared across its redials: one write in flight at most.
    slot: Arc<Semaphore>,
}

impl BoundSink {
    /// Takes the runner's one write slot (a cancelled wait writes nothing), then admits: a
    /// refusal spawns and writes nothing. The write's own task owns slot and admission until
    /// the write ends, so the gate drains and no second write starts after a timeout (A16).
    async fn owned<T, W>(
        &self,
        write: impl FnOnce(Arc<dyn InboundSink>) -> W,
    ) -> Result<T, SinkError>
    where
        T: Send + 'static,
        W: Future<Output = Result<T, SinkError>> + Send + 'static,
    {
        let slot = Arc::clone(&self.slot).acquire_owned().await;
        let slot = slot.map_err(|_| SinkError::from(WRITE_LOST))?;
        let admission = self.gate.admit().ok_or_else(|| SinkError::from(RETIRED))?;
        let sink = self
            .sink
            .get()
            .cloned()
            .ok_or_else(|| SinkError::from(UNBOUND))?;
        let write = write(sink);
        let task = tokio::spawn(async move {
            let ended = write.await;
            drop((admission, slot));
            ended
        });
        task.await
            .unwrap_or_else(|_| Err(SinkError::from(WRITE_LOST)))
    }
}

impl InboundSink for BoundSink {
    fn handle_inbound<'a>(
        &'a self,
        _channel_name: &'a str,
        messages: Vec<InboundMessage>,
    ) -> BoxFut<'a, Result<Vec<InboundMessage>, SinkError>> {
        let (name, id) = (self.name.clone(), self.channel_id);
        Box::pin(self.owned(move |sink| async move {
            sink.handle_verified_inbound(&name, id, messages).await
        }))
    }

    fn idle<'a>(&'a self, _channel_name: &'a str) -> BoxFut<'a, Result<(), SinkError>> {
        let (name, id) = (self.name.clone(), self.channel_id);
        Box::pin(self.owned(move |sink| async move { sink.idle_verified(&name, id).await }))
    }
}

/// The one Teams signing-key source every per-app verifier shares: at most one network
/// start per `TEAMS_KEYS_COOLDOWN`, whose result every call inside the window shares.
pub struct LiveTeamsKeys {
    http: Option<Arc<PlatformHttp>>,
    last: Mutex<KeysWindow>,
}

impl LiveTeamsKeys {
    /// A source whose key server is a loopback fake, on the production key path.
    pub fn for_loopback(origin: SocketAddr) -> Result<Self, AdapterError> {
        if !origin.ip().is_loopback() {
            return Err(AdapterError::Config(
                "Teams key origin must be loopback".into(),
            ));
        }
        let path = Url::parse(TEAMS_KEYS_URL)
            .map_err(|_| AdapterError::Config(KEYS_UNAVAILABLE.into()))?
            .path()
            .to_owned();
        let root = format!("http://{origin}{path}");
        let http = PlatformHttp::new("Teams", &root, None, KEYS_DEADLINE)?;
        Ok(Self {
            http: Some(Arc::new(http)),
            last: Mutex::default(),
        })
    }

    /// The current window's start, or a new spawned one that no caller can cancel.
    fn start(&self) -> watch::Receiver<Option<Option<Value>>> {
        let mut last = lock(&self.last);
        if let Some((at, receiver)) = last.as_ref()
            && at.elapsed() < TEAMS_KEYS_COOLDOWN
        {
            return receiver.clone();
        }
        let (sender, receiver) = watch::channel(None);
        let http = self.http.clone();
        tokio::spawn(async move {
            let keys = match http {
                Some(http) => tokio::time::timeout(KEYS_DEADLINE, fetch_keys(&http))
                    .await
                    .ok()
                    .flatten(),
                None => None,
            };
            sender.send_replace(Some(keys));
        });
        *last = Some((Instant::now(), receiver.clone()));
        receiver
    }
}

/// The source at the fixed production key URL.
impl Default for LiveTeamsKeys {
    fn default() -> Self {
        let http = PlatformHttp::new("Teams", TEAMS_KEYS_URL, None, KEYS_DEADLINE);
        Self {
            http: http.ok().map(Arc::new),
            last: Mutex::default(),
        }
    }
}

impl TeamsKeySource for LiveTeamsKeys {
    fn fetch(&self) -> AdapterCall<'_, Value> {
        Box::pin(async move {
            let mut receiver = self.start();
            let keys = match receiver.wait_for(Option::is_some).await {
                Ok(seen) => (*seen).clone().flatten(),
                Err(_) => None,
            };
            keys.ok_or_else(|| AdapterError::Transient(KEYS_UNAVAILABLE.into()))
        })
    }
}

/// One GET of the fixed path. A shape-valid set has a `keys` array with at least one entry
/// with a string `kid`; the verifier skips each entry it cannot use.
async fn fetch_keys(http: &PlatformHttp) -> Option<Value> {
    let answer = http.send_once(Method::GET, "", |request| request).await;
    let keys = answer.ok()?.json("Teams").ok()?;
    let kid = |key: &Value| key.get("kid").is_some_and(Value::is_string);
    let set = keys.get("keys").and_then(Value::as_array);
    set.is_some_and(|set| set.iter().any(kid)).then_some(keys)
}

fn address(adapter: &dyn ChannelAdapter) -> usize {
    std::ptr::from_ref(adapter).cast::<()>().addr()
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
