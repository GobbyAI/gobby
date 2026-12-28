//! Dormant Discord REST and interaction adapter.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::num::NonZeroUsize;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::body::Bytes;
use reqwest::header::HeaderMap;
use reqwest::multipart::{Form, Part};
use reqwest::{Method, RequestBuilder};
use serde_json::{Map, Value, json};
use tokio::time::{Instant, sleep_until};

use crate::adapter::{
    AdapterCall, AdapterError, ChannelAdapter, FetchedAttachment, InboundAttachment,
    InboundDelivery, InboundMessage, OutboundAttachment, OutboundMessage, PlatformIdentity,
    RateLimitReporter, RateLimitSink, SecretLookup,
};
use crate::discord_gateway;
use crate::message_chunks::chunk_message;
use crate::model::ChannelConfig;
use crate::platform_http::{MAX_RETRY_WAIT, PlatformHttp};
use crate::polling::InboundSink;

const PLATFORM: &str = "Discord";
const ORIGIN: &str = "https://discord.com/api/v10/";
const IDLE_TIMEOUT: Duration = Duration::from_secs(30);
const TEXT_LIMIT: NonZeroUsize = NonZeroUsize::new(2_000).expect("positive Discord text limit");

struct Connection {
    http: PlatformHttp,
    bot_token: String,
    waits: Mutex<HashMap<String, Instant>>,
}

/// REST sends and verified push normalization for Discord.
#[derive(Default)]
pub struct DiscordAdapter {
    loopback: Option<SocketAddr>,
    loopback_gateway: Option<SocketAddr>,
    connection: Mutex<Option<Arc<Connection>>>,
    rate_limit: RateLimitReporter,
}

impl std::fmt::Debug for DiscordAdapter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DiscordAdapter").finish_non_exhaustive()
    }
}

impl DiscordAdapter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Routes test requests to a literal loopback socket.
    pub fn with_loopback(address: SocketAddr) -> Result<Self, AdapterError> {
        if !address.ip().is_loopback() {
            return Err(AdapterError::Config(
                "Discord test origin must be loopback".into(),
            ));
        }
        Ok(Self {
            loopback: Some(address),
            ..Self::default()
        })
    }

    /// Configures a literal loopback REST endpoint and a literal loopback gateway socket.
    pub fn with_loopback_gateway(
        rest: SocketAddr,
        gateway: SocketAddr,
    ) -> Result<Self, AdapterError> {
        if !gateway.ip().is_loopback() {
            return Err(AdapterError::Config(
                "Discord test gateway must be loopback".into(),
            ));
        }
        Ok(Self {
            loopback_gateway: Some(gateway),
            ..Self::with_loopback(rest)?
        })
    }

    /// Runs a caller-owned gateway session until cancellation or terminal failure.
    ///
    /// The owner runs one future per channel and joins it before disconnecting.
    pub fn run_gateway<'a>(
        &'a self,
        channel: &'a str,
        sink: &'a dyn InboundSink,
    ) -> AdapterCall<'a, ()> {
        Box::pin(async move {
            if self.loopback.is_some() && self.loopback_gateway.is_none() {
                return Err(AdapterError::Config(
                    "Discord test gateway socket is required".into(),
                ));
            }
            let connection = self.connected()?;
            discord_gateway::run(
                &connection.http,
                &self.rate_limit,
                &connection.bot_token,
                self.loopback_gateway,
                channel,
                sink,
            )
            .await
        })
    }

    fn open(
        &self,
        channel: &ChannelConfig,
        secrets: &dyn SecretLookup,
    ) -> Result<(), AdapterError> {
        let reference = match channel.config_json.get("bot_token") {
            None => "$secret:DISCORD_BOT_TOKEN",
            Some(value) => value.as_str().ok_or_else(missing_token)?,
        };
        let name = reference.strip_prefix("$secret:").unwrap_or(reference);
        let token = (!name.is_empty())
            .then(|| secrets.resolve(name))
            .flatten()
            .filter(|token| !token.is_empty())
            .ok_or_else(missing_token)?;
        let root = self
            .loopback
            .map_or_else(|| ORIGIN.into(), |addr| format!("http://{addr}/api/v10/"));
        let credential = format!("Bot {token}");
        let http = PlatformHttp::new(PLATFORM, &root, Some(&credential), IDLE_TIMEOUT)?;
        *self
            .connection
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(Connection {
            http,
            bot_token: token,
            waits: Mutex::default(),
        }));
        Ok(())
    }

    fn connected(&self) -> Result<Arc<Connection>, AdapterError> {
        self.connection
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .ok_or_else(|| AdapterError::Config("Discord adapter is disconnected".into()))
    }
}

impl ChannelAdapter for DiscordAdapter {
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
        Box::pin(async move { self.open(channel, secrets) })
    }

    fn disconnect(&self) -> AdapterCall<'_, ()> {
        Box::pin(async {
            self.connection
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take();
            Ok(())
        })
    }

    fn inbound<'a>(
        &'a self,
        delivery: InboundDelivery<'a>,
    ) -> AdapterCall<'a, Vec<InboundMessage>> {
        Box::pin(async move {
            match delivery {
                InboundDelivery::Pushed { payload, .. } => {
                    Ok(parse_push(payload)?.into_iter().collect())
                }
                InboundDelivery::Poll => Ok(Vec::new()),
            }
        })
    }

    fn acknowledge<'a>(&'a self, _stored: &'a [InboundMessage]) -> AdapterCall<'a, ()> {
        Box::pin(async { Ok(()) })
    }

    fn outbound<'a>(&'a self, message: &'a OutboundMessage) -> AdapterCall<'a, Option<String>> {
        Box::pin(async move {
            let connection = self.connected()?;
            let route = message_route(message)?;
            if message.content_type == "embed" {
                let payload = embed_payload(message)?;
                return connection
                    .post(&self.rate_limit, &route, |request| request.json(&payload))
                    .await;
            }
            let mut last = None;
            for chunk in chunk_message(&message.content, TEXT_LIMIT) {
                let payload = json!({"content": chunk, "allowed_mentions": disabled_mentions()});
                last = connection
                    .post(&self.rate_limit, &route, |request| request.json(&payload))
                    .await?;
            }
            Ok(last)
        })
    }

    fn send_attachment<'a>(
        &'a self,
        message: &'a OutboundMessage,
        attachment: &'a OutboundAttachment,
        bytes: &'a [u8],
    ) -> AdapterCall<'a, Option<String>> {
        Box::pin(async move {
            let connection = self.connected()?;
            let route = message_route(message)?;
            let filename = &attachment.filename;
            let mime = &attachment.content_type;
            if filename.chars().any(char::is_control) {
                return Err(AdapterError::Platform(
                    "invalid Discord attachment filename".into(),
                ));
            }
            if mime.chars().any(char::is_control) || Part::text("").mime_str(mime).is_err() {
                return Err(AdapterError::Platform(
                    "invalid Discord attachment MIME type".into(),
                ));
            }

            // The admitted bytes, read once by shared admission within the cap.
            let bytes = Bytes::from(bytes.to_vec());
            let mut payload = json!({"allowed_mentions": disabled_mentions()});
            if !message.content.is_empty() {
                payload["content"] = json!(message.content);
            }
            let payload = payload.to_string();
            connection
                .post(&self.rate_limit, &route, |request| {
                    let part = Part::stream(bytes.clone())
                        .file_name(filename.clone())
                        .mime_str(mime)
                        .expect(
                            "Discord attachment MIME validated before constructing the request",
                        );
                    request.multipart(
                        Form::new()
                            .text("payload_json", payload.clone())
                            .part("files[0]", part),
                    )
                })
                .await
        })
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

impl Connection {
    async fn post(
        &self,
        rate_limit: &RateLimitReporter,
        route: &str,
        shape: impl Fn(RequestBuilder) -> RequestBuilder,
    ) -> Result<Option<String>, AdapterError> {
        let deadline = self
            .waits
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(route)
            .copied();
        if let Some(deadline) = deadline.filter(|deadline| *deadline > Instant::now()) {
            sleep_until(deadline).await;
        }
        let answer = self
            .http
            .send(Method::POST, route, &|wait| rate_limit.report(wait), shape)
            .await?;
        self.update_wait(route, &answer.headers);
        let mut reply = answer.json(PLATFORM)?;
        let id = reply
            .as_object_mut()
            .ok_or_else(invalid_response)?
            .remove("id");
        match id {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(id)) => Ok(Some(id)),
            Some(_) => Err(invalid_response()),
        }
    }

    fn update_wait(&self, route: &str, headers: &HeaderMap) {
        let now = Instant::now();
        let mut waits = self.waits.lock().unwrap_or_else(PoisonError::into_inner);
        waits.retain(|_, deadline| *deadline > now);
        let Some(remaining) = headers.get("x-ratelimit-remaining") else {
            return;
        };
        let remaining = remaining
            .to_str()
            .ok()
            .and_then(|value| value.trim().parse::<i64>().ok())
            .unwrap_or_default();
        if remaining == 0
            && let Some(wait) = reset_wait(headers)
        {
            waits.insert(route.to_owned(), now + wait);
        } else {
            waits.remove(route);
        }
    }
}

fn reset_wait(headers: &HeaderMap) -> Option<Duration> {
    let reset: f64 = headers
        .get("x-ratelimit-reset")?
        .to_str()
        .ok()?
        .trim()
        .parse()
        .ok()?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_secs_f64();
    let wait = reset - now;
    (wait.is_finite() && wait > 0.0)
        .then(|| Duration::from_secs_f64(wait.min(MAX_RETRY_WAIT.as_secs_f64())))
}

fn missing_token() -> AdapterError {
    AdapterError::Config("Discord bot token is required".into())
}

fn invalid_response() -> AdapterError {
    AdapterError::Platform("invalid Discord message response".into())
}

fn message_route(message: &OutboundMessage) -> Result<String, AdapterError> {
    let destination = message
        .platform_thread_id
        .as_deref()
        .filter(|thread| !thread.is_empty())
        .unwrap_or(&message.platform_destination);
    if destination.is_empty()
        || !destination
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    {
        return Err(AdapterError::Config("invalid Discord destination".into()));
    }
    Ok(format!("channels/{destination}/messages"))
}

fn disabled_mentions() -> Value {
    json!({"parse": []})
}

fn embed_payload(message: &OutboundMessage) -> Result<Value, AdapterError> {
    let invalid = || AdapterError::Platform("invalid Discord embed data".into());
    let embeds = match serde_json::from_str(&message.content).map_err(|_| invalid())? {
        object @ Value::Object(_) => vec![object],
        Value::Array(embeds) => embeds,
        _ => return Err(invalid()),
    };
    for embed in &embeds {
        let fields = embed.as_object().ok_or_else(invalid)?;
        for (name, limit) in [("title", 256), ("description", 4_096)] {
            if let Some(field) = fields.get(name) {
                let field = field.as_str().ok_or_else(invalid)?;
                if field.chars().count() > limit {
                    return Err(invalid());
                }
            }
        }
        if let Some(fields) = fields.get("fields") {
            let fields = fields.as_array().ok_or_else(invalid)?;
            if fields.len() > 25 || fields.iter().any(|field| !field.is_object()) {
                return Err(invalid());
            }
        }
    }
    let mut payload = json!({"embeds": embeds, "allowed_mentions": disabled_mentions()});
    if let Some(fallback) = message
        .metadata
        .get("fallback_text")
        .and_then(Value::as_str)
        .filter(|fallback| !fallback.is_empty())
    {
        payload["content"] = json!(fallback);
    }
    Ok(payload)
}

fn parse_push(payload: &[u8]) -> Result<Option<InboundMessage>, AdapterError> {
    let mut root: Map<String, Value> =
        serde_json::from_slice(payload).map_err(|_| AdapterError::Malformed)?;
    if root.get("type").and_then(Value::as_u64) == Some(1) {
        return Ok(Some(InboundMessage {
            content: json!({"type": 1}).to_string(),
            content_type: "interaction_ping".into(),
            platform_destination: String::new(),
            platform_message_id: None,
            platform_thread_id: None,
            sender: None,
            attachments: Vec::new(),
            metadata: Map::new(),
        }));
    }
    if root.get("t").and_then(Value::as_str) == Some("MESSAGE_REACTION_ADD") {
        return parse_reaction(root.remove("d"));
    }
    parse_text(root)
}

pub(super) fn parse_text(
    mut root: Map<String, Value>,
) -> Result<Option<InboundMessage>, AdapterError> {
    root.remove("token");
    let data = if root.contains_key("content") {
        Some(&root)
    } else {
        object(root.get("data"))?
    };
    let Some(data) = data else {
        return Ok(None);
    };
    let Some(content) = nonempty(data, "content")? else {
        return Ok(None);
    };
    let Some(destination) = nonempty(&root, "channel_id")? else {
        return Ok(None);
    };
    let Some(author) = user(&root, "author")? else {
        return Ok(None);
    };
    let Some(id) = nonempty(author, "id")? else {
        return Ok(None);
    };
    let username = nonempty(author, "username")?.unwrap_or(id);
    let message_id = match nonempty(&root, "id")? {
        Some(id) => Some(id),
        None => string(data, "id")?,
    };
    let thread_id = match object(root.get("thread"))?.filter(|thread| !thread.is_empty()) {
        Some(thread) => string(thread, "id")?,
        None => match object(root.get("message_reference"))? {
            Some(reference) => string(reference, "channel_id")?,
            None => None,
        },
    };
    let mut message = inbound_message("text", content, destination, message_id, id, username);
    message.platform_thread_id = thread_id.map(str::to_owned);
    root.extend(std::mem::take(&mut message.metadata));
    message.metadata = root;
    Ok(Some(message))
}

pub(super) fn parse_reaction(data: Option<Value>) -> Result<Option<InboundMessage>, AdapterError> {
    let mut data = match data {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::Object(data)) => data,
        Some(_) => return Err(AdapterError::Malformed),
    };
    data.remove("token");
    let (Some(id), Some(destination), Some(target), Some(emoji)) = (
        nonempty(&data, "user_id")?,
        nonempty(&data, "channel_id")?,
        nonempty(&data, "message_id")?,
        object(data.get("emoji"))?,
    ) else {
        return Ok(None);
    };
    let Some(name) = nonempty(emoji, "name")? else {
        return Ok(None);
    };
    let emoji_id = nonempty(emoji, "id")?.unwrap_or(name);
    let username = match user(&data, "user")? {
        Some(user) => nonempty(user, "username")?.unwrap_or(id),
        None => id,
    };
    let reaction_id = format!("reaction:added:{destination}:{target}:{id}:{emoji_id}");
    let mut message = inbound_message(
        "reaction",
        name,
        destination,
        Some(&reaction_id),
        id,
        username,
    );
    message
        .metadata
        .insert("reaction_target_message_id".into(), json!(target));
    message
        .metadata
        .insert("reaction_action".into(), json!("added"));
    data.extend(std::mem::take(&mut message.metadata));
    message.metadata = data;
    Ok(Some(message))
}

fn inbound_message(
    kind: &str,
    content: &str,
    destination: &str,
    message_id: Option<&str>,
    sender: &str,
    username: &str,
) -> InboundMessage {
    InboundMessage {
        content: content.into(),
        content_type: kind.into(),
        platform_destination: destination.into(),
        platform_message_id: message_id.map(str::to_owned),
        platform_thread_id: None,
        sender: Some(PlatformIdentity {
            platform_user_id: sender.into(),
            display_name: Some(username.into()),
        }),
        attachments: Vec::new(),
        metadata: Map::from_iter([
            ("platform_channel_id".into(), json!(destination)),
            ("external_username".into(), json!(username)),
        ]),
    }
}

fn user<'a>(
    payload: &'a Map<String, Value>,
    fallback: &str,
) -> Result<Option<&'a Map<String, Value>>, AdapterError> {
    if let Some(member) = object(payload.get("member"))?
        && let Some(user) = object(member.get("user"))?.filter(|user| !user.is_empty())
    {
        return Ok(Some(user));
    }
    object(payload.get(fallback))
}

fn object(value: Option<&Value>) -> Result<Option<&Map<String, Value>>, AdapterError> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Object(object)) => Ok(Some(object)),
        Some(_) => Err(AdapterError::Malformed),
    }
}

fn string<'a>(
    object: &'a Map<String, Value>,
    field: &str,
) -> Result<Option<&'a str>, AdapterError> {
    match object.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value)),
        Some(_) => Err(AdapterError::Malformed),
    }
}

fn nonempty<'a>(
    object: &'a Map<String, Value>,
    field: &str,
) -> Result<Option<&'a str>, AdapterError> {
    Ok(string(object, field)?.filter(|value| !value.is_empty()))
}
