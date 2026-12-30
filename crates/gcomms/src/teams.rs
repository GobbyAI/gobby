//! Dormant Bot Framework adapter.

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use reqwest::{Method, Url};
use serde_json::{Map, Value, json};
use tokio::sync::Mutex as AsyncMutex;
use tokio::time::{Instant, timeout};
use uuid::Uuid;

use crate::adapter::{
    AdapterCall, AdapterError, ChannelAdapter, FetchedAttachment, InboundAttachment,
    InboundDelivery, InboundMessage, OutboundAttachment, OutboundMessage, PlatformIdentity,
    RateLimitReporter, RateLimitSink, SecretLookup,
};
use crate::model::ChannelConfig;
use crate::platform_http::{Failure, PlatformHttp, PlatformHttpError};
use crate::webhook_ingress::VerifiedTeamsDelivery;

mod routes;
pub use routes::TeamsRouteStore;

const PLATFORM: &str = "Teams";
const TOKEN_ORIGIN: &str = "https://login.microsoftonline.com";
const TOKEN_PATH: &str = "botframework.com/oauth2/v2.0/token";
const TOKEN_SCOPE: &str = "https://api.botframework.com/.default";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_TOKEN_LIFETIME: u64 = 3_600;
const REFRESH_EARLY: u64 = 300;

/// Bound the in-process route map used by standalone adapters without a hub.
const MAX_CONVERSATION_ROUTES: usize = 1_024;

struct Loopback {
    oauth: SocketAddr,
    connector: SocketAddr,
    service_root: Url,
}

#[derive(Default)]
struct ConnectionState {
    generation: u64,
    connected: Option<Arc<Connection>>,
}

struct Connection {
    channel_id: Uuid,
    app_id: String,
    app_password: String,
    oauth: PlatformHttp,
    token: AsyncMutex<Token>,
    durable_routes: Option<TeamsRouteStore>,
    routes: Mutex<VecDeque<(String, Url)>>,
}

struct Token {
    value: String,
    refresh_at: Instant,
}

/// One Teams channel connection.
#[derive(Default)]
pub struct TeamsAdapter {
    loopback: Option<Loopback>,
    state: Mutex<ConnectionState>,
    rate_limit: RateLimitReporter,
}

impl TeamsAdapter {
    /// Creates an unconnected Teams adapter with production endpoint policy.
    pub fn new() -> Self {
        Self::default()
    }

    /// Supplies scripted endpoints for in-process adapter tests.
    #[doc(hidden)]
    pub fn for_loopback(
        oauth: SocketAddr,
        connector: SocketAddr,
        verified_service_root: &str,
    ) -> Result<Self, AdapterError> {
        if !oauth.ip().is_loopback() || !connector.ip().is_loopback() {
            return Err(AdapterError::Config(
                "Teams endpoints must be loopback".into(),
            ));
        }
        Ok(Self {
            loopback: Some(Loopback {
                oauth,
                connector,
                service_root: service_root(verified_service_root)?,
            }),
            ..Self::default()
        })
    }

    /// Connects the native generation with its authoritative, credential-bound route store.
    pub async fn connect_with_routes(
        &self,
        channel: &ChannelConfig,
        secrets: &dyn SecretLookup,
        routes: TeamsRouteStore,
    ) -> Result<(), AdapterError> {
        self.authenticate(channel, secrets, Some(routes)).await
    }

    fn state(&self) -> MutexGuard<'_, ConnectionState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn invalidate(&self) -> u64 {
        let mut state = self.state();
        state.generation = state.generation.wrapping_add(1);
        state.connected = None;
        state.generation
    }

    fn connection(&self) -> Result<Arc<Connection>, AdapterError> {
        self.state()
            .connected
            .clone()
            .ok_or_else(|| AdapterError::Config("Teams adapter is disconnected".into()))
    }

    async fn authenticate(
        &self,
        channel: &ChannelConfig,
        secrets: &dyn SecretLookup,
        durable_routes: Option<TeamsRouteStore>,
    ) -> Result<(), AdapterError> {
        let generation = self.invalidate();
        let app_id = teams_app_id(channel, secrets)
            .ok_or_else(|| AdapterError::Config("Teams app ID is required".into()))?;
        let app_password = teams_secret(channel, "app_password", secrets)
            .ok_or_else(|| AdapterError::Config("Teams app password is required".into()))?;
        let oauth_origin = self
            .loopback
            .as_ref()
            .map(|local| format!("http://{}", local.oauth));
        let oauth = PlatformHttp::new(
            PLATFORM,
            oauth_origin.as_deref().unwrap_or(TOKEN_ORIGIN),
            None,
            REQUEST_TIMEOUT,
        )?;
        let token = refresh_token(&oauth, &app_id, &app_password).await?;
        let mut state = self.state();
        if state.generation != generation {
            return Err(AdapterError::Config(
                "Teams connection was superseded".into(),
            ));
        }
        state.connected = Some(Arc::new(Connection {
            channel_id: channel.id,
            app_id,
            app_password,
            oauth,
            token: AsyncMutex::new(token),
            durable_routes,
            routes: Mutex::default(),
        }));
        Ok(())
    }

    async fn send_activity(
        &self,
        message: &OutboundMessage,
    ) -> Result<Option<String>, AdapterError> {
        let connection = self.connection()?;
        let segment = conversation_segment(&message.platform_destination)?;
        let root = connection.route(&message.platform_destination).await?;
        if let Some(origin) = message.metadata.get(TEAMS_REPLY_SERVICE_URL) {
            let origin = origin.as_str().ok_or_else(|| {
                AdapterError::Config("Teams reply has no originating route".into())
            })?;
            if service_root(origin)? != root {
                return Err(AdapterError::Config("Teams reply route changed".into()));
            }
        }
        let activity = outgoing_activity(message)?;
        let local_root = self
            .loopback
            .as_ref()
            .map(|local| {
                if local.service_root != root {
                    return Err(AdapterError::Config(
                        "Teams service URL does not match the fixture".into(),
                    ));
                }
                Ok(format!("http://{}{}", local.connector, root.path()))
            })
            .transpose()?;
        let authorization = connection.authorization().await?;
        let connector = PlatformHttp::new(
            PLATFORM,
            local_root.as_deref().unwrap_or(root.as_str()),
            Some(&authorization),
            REQUEST_TIMEOUT,
        )?;
        let path = format!("v3/conversations/{segment}/activities");
        let answer = connector
            .send(
                Method::POST,
                &path,
                &|wait| self.rate_limit.report(wait),
                |request| request.json(&activity),
            )
            .await?;
        response_id(&answer.json(PLATFORM)?)
    }

    async fn verified_messages(
        &self,
        delivery: VerifiedTeamsDelivery<'_>,
    ) -> Result<Vec<InboundMessage>, AdapterError> {
        let connection = self.connection()?;
        let payload = delivery
            .payload_for(connection.channel_id, &connection.app_id)
            .ok_or_else(|| {
                AdapterError::Config("Teams delivery does not match the connection".into())
            })?;
        let activity: Map<String, Value> =
            serde_json::from_slice(payload).map_err(|_| AdapterError::Malformed)?;
        let service = text_field(activity.get("serviceUrl")).ok_or(AdapterError::Malformed)?;
        let root = service_root(service).ok();
        let Some(message) = incoming_message(&activity, root.as_ref().map(|_| service)) else {
            return Ok(Vec::new());
        };
        if usable_conversation_id(&message.platform_destination) {
            connection
                .update_route(&message.platform_destination, root)
                .await?;
        }
        Ok(vec![message])
    }
}

impl Connection {
    async fn route(&self, destination: &str) -> Result<Url, AdapterError> {
        let missing = || AdapterError::Config("Teams conversation has no verified route".into());
        if let Some(store) = &self.durable_routes {
            let root = store.lookup(&self.app_id, destination).await?;
            return service_root(root.as_deref().ok_or_else(missing)?);
        }
        self.routes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .find(|(id, _)| id == destination)
            .map(|(_, root)| root.clone())
            .ok_or_else(missing)
    }

    async fn update_route(&self, destination: &str, root: Option<Url>) -> Result<(), AdapterError> {
        if let Some(store) = &self.durable_routes {
            return store
                .observe(&self.app_id, destination, root.as_ref().map(Url::as_str))
                .await;
        }
        let mut routes = self.routes.lock().unwrap_or_else(PoisonError::into_inner);
        routes.retain(|(id, _)| id != destination);
        let Some(root) = root else {
            return Ok(());
        };
        if routes.len() == MAX_CONVERSATION_ROUTES {
            routes.pop_front();
        }
        routes.push_back((destination.to_owned(), root));
        Ok(())
    }

    async fn authorization(&self) -> Result<String, AdapterError> {
        let mut token = self.token.lock().await;
        if Instant::now() >= token.refresh_at {
            *token = refresh_token(&self.oauth, &self.app_id, &self.app_password).await?;
        }
        Ok(format!("Bearer {}", token.value))
    }
}

/// Use the same stored app ID for OAuth and the webhook audience. Ingress used to take a
/// plain setting literally. As in Python's communications/lifecycle.py:342–366,
/// either spelling of a secret reference now looks up a stored name.
pub(crate) fn teams_app_id(channel: &ChannelConfig, secrets: &dyn SecretLookup) -> Option<String> {
    teams_secret(channel, "app_id", secrets)
}

fn teams_secret(channel: &ChannelConfig, key: &str, secrets: &dyn SecretLookup) -> Option<String> {
    let reference = channel.config_json.get(key)?.as_str()?;
    let name = reference.strip_prefix("$secret:").unwrap_or(reference);
    if name.is_empty() {
        return None;
    }
    secrets.resolve(name).filter(|value| !value.is_empty())
}

async fn refresh_token(
    oauth: &PlatformHttp,
    app_id: &str,
    password: &str,
) -> Result<Token, AdapterError> {
    let form = [
        ("grant_type", "client_credentials"),
        ("client_id", app_id),
        ("client_secret", password),
        ("scope", TOKEN_SCOPE),
    ];
    let request = oauth.send_once(Method::POST, TOKEN_PATH, |request| request.form(&form));
    let answer = timeout(REQUEST_TIMEOUT, request)
        .await
        .map_err(|_| AdapterError::Transient("Teams OAuth request timed out".into()))?
        .map_err(oauth_error)?;
    let value = answer.json(PLATFORM)?;
    let invalid = || AdapterError::Platform("invalid Teams OAuth response".into());
    let value = value.as_object().ok_or_else(invalid)?;
    let token = text_field(value.get("access_token"))
        .filter(|token| valid_bearer(token))
        .ok_or_else(invalid)?;
    let lifetime = match value.get("expires_in") {
        Some(expiry) => expiry.as_u64().ok_or_else(invalid)?,
        None => DEFAULT_TOKEN_LIFETIME,
    };
    let refresh_at = Instant::now()
        .checked_add(Duration::from_secs(lifetime.saturating_sub(REFRESH_EARLY)))
        .ok_or_else(invalid)?;
    Ok(Token {
        value: token.to_owned(),
        refresh_at,
    })
}

fn oauth_error(error: PlatformHttpError) -> AdapterError {
    if matches!(
        error.failure,
        Failure::Status {
            status: 400 | 401 | 403,
            ..
        }
    ) {
        AdapterError::Config("Teams OAuth request refused".into())
    } else {
        error.into()
    }
}

fn valid_bearer(token: &str) -> bool {
    let value = token.trim_end_matches('=');
    !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-._~+/".contains(&byte))
}

/// Internal outbound metadata binding a chat reply to its verified inbound route.
pub const TEAMS_REPLY_SERVICE_URL: &str = "teams_reply_service_url";

fn service_root(raw: &str) -> Result<Url, AdapterError> {
    let refuse = || AdapterError::Config("invalid Teams service URL".into());
    let location = raw.strip_prefix("https://").ok_or_else(refuse)?;
    let (authority, path) = location.split_once('/').unwrap_or((location, ""));
    if authority.is_empty()
        || authority.contains(['@', '%'])
        || raw.contains(['\\', '?', '#'])
        || raw
            .bytes()
            .any(|byte| byte.is_ascii_control() || byte.is_ascii_whitespace())
    {
        return Err(refuse());
    }
    let root = Url::parse(raw).map_err(|_| refuse())?;
    if root.domain().is_none()
        || root.port().is_some()
        || root.path().strip_prefix('/') != Some(path)
    {
        return Err(refuse());
    }
    Ok(root)
}

fn usable_conversation_id(id: &str) -> bool {
    !matches!(id, "" | "." | "..")
        && !id
            .bytes()
            .any(|byte| byte.is_ascii_control() || matches!(byte, b'/' | b'\\'))
        && !id
            .as_bytes()
            .windows(3)
            .any(|part| part.eq_ignore_ascii_case(b"%2f") || part.eq_ignore_ascii_case(b"%5c"))
}

fn conversation_segment(id: &str) -> Result<String, AdapterError> {
    if !usable_conversation_id(id) {
        return Err(AdapterError::Config("invalid Teams conversation ID".into()));
    }
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut segment = String::with_capacity(id.len());
    for byte in id.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
            segment.push(char::from(byte));
        } else {
            segment.push('%');
            segment.push(char::from(HEX[usize::from(byte >> 4)]));
            segment.push(char::from(HEX[usize::from(byte & 0xf)]));
        }
    }
    Ok(segment)
}

fn text_field(field: Option<&Value>) -> Option<&str> {
    field?.as_str().filter(|value| !value.is_empty())
}

fn incoming_message(
    activity: &Map<String, Value>,
    service: Option<&str>,
) -> Option<InboundMessage> {
    if activity.get("type")?.as_str()? != "message" {
        return None;
    }
    let from = activity.get("from")?.as_object()?;
    let conversation = activity.get("conversation")?.as_object()?;
    let sender = text_field(from.get("id"))?;
    let display = text_field(from.get("name")).unwrap_or(sender);
    let destination = text_field(conversation.get("id"))?;
    let content = text_field(activity.get("text"))?;
    let bot = activity
        .get("recipient")
        .and_then(|recipient| text_field(recipient.get("id")));
    let mut metadata = Map::from_iter([
        ("platform_channel_id".to_owned(), json!(destination)),
        ("external_username".to_owned(), json!(display)),
        (
            "conversation_reference".to_owned(),
            json!({
                "service_url": service,
                "conversation_id": destination,
                "tenant_id": text_field(conversation.get("tenantId")),
                "bot_id": bot,
            }),
        ),
    ]);
    if let Some(service) = service {
        metadata.insert("service_url".to_owned(), json!(service));
    }
    Some(InboundMessage {
        content: content.to_owned(),
        content_type: "text".to_owned(),
        platform_message_id: text_field(activity.get("id")).map(str::to_owned),
        platform_thread_id: text_field(activity.get("replyToId")).map(str::to_owned),
        platform_destination: destination.to_owned(),
        sender: Some(PlatformIdentity {
            platform_user_id: sender.to_owned(),
            display_name: Some(display.to_owned()),
        }),
        attachments: Vec::new(),
        metadata,
    })
}

fn outgoing_activity(message: &OutboundMessage) -> Result<Value, AdapterError> {
    let mut activity = json!({"type": "message", "text": message.content});
    if message.content_type == "adaptive_card" {
        let card: Map<String, Value> = serde_json::from_str(&message.content).map_err(|_| {
            AdapterError::Config("Teams Adaptive Card must be a JSON object".into())
        })?;
        activity["text"] = json!("");
        activity["attachments"] = json!([{
            "contentType": "application/vnd.microsoft.card.adaptive",
            "content": card,
        }]);
    }
    if let Some(reply) = message
        .platform_thread_id
        .as_deref()
        .filter(|reply| !reply.is_empty())
    {
        activity["replyToId"] = json!(reply);
    }
    Ok(activity)
}

fn response_id(value: &Value) -> Result<Option<String>, AdapterError> {
    let invalid = || AdapterError::Platform("invalid Teams Activity response".into());
    let object = value.as_object().ok_or_else(invalid)?;
    match object.get("id") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(id)) => Ok((!id.is_empty()).then(|| id.to_owned())),
        Some(Value::Number(id)) => Ok((id.as_f64() != Some(0.0)).then(|| id.to_string())),
        _ => Err(invalid()),
    }
}

impl ChannelAdapter for TeamsAdapter {
    fn bind_rate_limit(&self, sink: RateLimitSink) {
        self.rate_limit.bind(sink);
    }

    fn supports_webhooks(&self) -> bool {
        true
    }

    fn supports_polling(&self) -> bool {
        false
    }

    fn connect<'a>(
        &'a self,
        channel: &'a ChannelConfig,
        secrets: &'a dyn SecretLookup,
    ) -> AdapterCall<'a, ()> {
        Box::pin(self.authenticate(channel, secrets, None))
    }

    fn disconnect(&self) -> AdapterCall<'_, ()> {
        Box::pin(async {
            self.invalidate();
            Ok(())
        })
    }

    fn inbound<'a>(
        &'a self,
        delivery: InboundDelivery<'a>,
    ) -> AdapterCall<'a, Vec<InboundMessage>> {
        Box::pin(async move {
            match delivery {
                InboundDelivery::Poll => Ok(Vec::new()),
                InboundDelivery::Pushed { .. } => Err(AdapterError::Config(
                    "Teams delivery requires verification".into(),
                )),
            }
        })
    }

    fn inbound_verified_teams<'a>(
        &'a self,
        delivery: VerifiedTeamsDelivery<'a>,
    ) -> AdapterCall<'a, Vec<InboundMessage>> {
        Box::pin(self.verified_messages(delivery))
    }

    fn acknowledge<'a>(&'a self, _stored: &'a [InboundMessage]) -> AdapterCall<'a, ()> {
        Box::pin(async { Ok(()) })
    }

    fn outbound<'a>(&'a self, message: &'a OutboundMessage) -> AdapterCall<'a, Option<String>> {
        Box::pin(self.send_activity(message))
    }

    fn send_attachment<'a>(
        &'a self,
        _message: &'a OutboundMessage,
        _attachment: &'a OutboundAttachment,
        _bytes: &'a [u8],
    ) -> AdapterCall<'a, Option<String>> {
        Box::pin(async { Err(AdapterError::Unsupported) })
    }

    fn fetch_attachment<'a>(
        &'a self,
        _attachment: &'a InboundAttachment,
        _into: &'a Path,
        _max_bytes: u64,
    ) -> AdapterCall<'a, FetchedAttachment> {
        Box::pin(async { Err(AdapterError::Unsupported) })
    }
}
