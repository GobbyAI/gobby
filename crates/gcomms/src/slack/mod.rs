//! Slack Events API and Web API adapter.

mod inbound;
mod upload;

use std::num::NonZeroUsize;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use reqwest::Method;
use serde_json::{Value, json};

use crate::adapter::{
    AdapterCall, AdapterError, ChannelAdapter, FetchedAttachment, InboundAttachment,
    InboundDelivery, InboundMessage, OutboundAttachment, OutboundMessage, RateLimitReporter,
    RateLimitSink, SecretLookup,
};
use crate::message_chunks::chunk_message;
use crate::model::ChannelConfig;
use crate::platform_http::{Failure, PlatformHttp, PlatformHttpError};
use upload::UploadOrigin;

const PLATFORM: &str = "Slack";
const API_ROOT: &str = "https://slack.com/api/";
const AUTH_DEADLINE: Duration = Duration::from_secs(30);
const MESSAGE_LIMIT: NonZeroUsize = NonZeroUsize::new(3000).unwrap();

#[derive(Default)]
struct Connection {
    generation: u64,
    client: Option<Arc<PlatformHttp>>,
    bot_user_id: Option<String>,
}

/// Slack transport with a webhook decoder and an authenticated outbound connection.
pub struct SlackAdapter {
    api_root: String,
    upload_origin: UploadOrigin,
    connection: Mutex<Connection>,
    rate_limit: RateLimitReporter,
}

impl SlackAdapter {
    /// Opens a Slack adapter with the production endpoint policy.
    pub fn new() -> Self {
        Self {
            api_root: API_ROOT.into(),
            upload_origin: UploadOrigin::Slack,
            connection: Mutex::default(),
            rate_limit: RateLimitReporter::default(),
        }
    }

    /// Injects scripted loopback HTTP endpoints for wire tests.
    #[doc(hidden)]
    pub fn for_loopback(api_root: &str, upload_root: Option<&str>) -> Result<Self, AdapterError> {
        let api = upload::loopback_url(api_root)?;
        if api.query().is_some() {
            return Err(AdapterError::Config("Slack API root has a query".into()));
        }
        let upload_origin = upload_root
            .map(upload::loopback_url)
            .transpose()?
            .map_or(UploadOrigin::Slack, UploadOrigin::Loopback);
        Ok(Self {
            api_root: api.to_string(),
            upload_origin,
            connection: Mutex::default(),
            rate_limit: RateLimitReporter::default(),
        })
    }

    /// Checks a Slack upload destination against the production origin policy.
    pub fn validate_upload_url(candidate: &str) -> Result<(), AdapterError> {
        UploadOrigin::Slack.validate(candidate).map(|_| ())
    }

    fn connection(&self) -> MutexGuard<'_, Connection> {
        self.connection
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn invalidate_connection(&self) -> u64 {
        let mut connection = self.connection();
        connection.generation = connection.generation.wrapping_add(1);
        connection.client = None;
        connection.bot_user_id = None;
        connection.generation
    }

    fn client(&self) -> Result<Arc<PlatformHttp>, AdapterError> {
        self.connection()
            .client
            .clone()
            .ok_or_else(|| AdapterError::Config("Slack adapter is disconnected".into()))
    }

    async fn authenticate(
        &self,
        channel: &ChannelConfig,
        secrets: &dyn SecretLookup,
    ) -> Result<(), AdapterError> {
        let generation = self.invalidate_connection();
        let token = channel
            .config_json
            .get("bot_token")
            .and_then(Value::as_str)
            .map(|reference| reference.strip_prefix("$secret:").unwrap_or(reference))
            .filter(|name| !name.is_empty())
            .and_then(|name| secrets.resolve(name))
            .filter(|token| !token.is_empty())
            .ok_or_else(|| AdapterError::Config("Slack bot token is required".into()))?;
        let authorization = format!("Bearer {token}");
        let client = PlatformHttp::new(
            PLATFORM,
            &self.api_root,
            Some(&authorization),
            AUTH_DEADLINE,
        )?;
        let answer = tokio::time::timeout(
            AUTH_DEADLINE,
            client.send_once(Method::POST, "auth.test", |request| request),
        )
        .await
        .map_err(|_| AdapterError::Transient("Slack auth.test timed out".into()))?
        .map_err(auth_error)?;
        let answer = answer.json(PLATFORM)?;
        match answer.get("ok").and_then(Value::as_bool) {
            Some(true) => {}
            Some(false) => return Err(AdapterError::Config("Slack auth.test refused".into())),
            None => {
                return Err(AdapterError::Platform(
                    "invalid Slack auth.test response".into(),
                ));
            }
        }
        let mut connection = self.connection();
        if connection.generation != generation {
            return Err(AdapterError::Config(
                "Slack connection was superseded".into(),
            ));
        }
        connection.client = Some(Arc::new(client));
        connection.bot_user_id = answer
            .get("user_id")
            .and_then(Value::as_str)
            .filter(|user| !user.is_empty())
            .map(str::to_owned);
        Ok(())
    }

    async fn send_message(
        &self,
        message: &OutboundMessage,
    ) -> Result<Option<String>, AdapterError> {
        let client = self.client()?;
        let destination = destination(message)?;
        if message.content_type == "blocks" {
            let blocks = parse_blocks(&message.content)?;
            let fallback = message
                .metadata
                .get("fallback_text")
                .cloned()
                .unwrap_or_else(|| json!("Message from Gobby"));
            return post_message(
                &client,
                &self.rate_limit,
                json!({"channel": destination, "blocks": blocks, "text": fallback}),
                thread(message),
            )
            .await;
        }
        let mut last = None;
        for chunk in chunk_message(&message.content, MESSAGE_LIMIT) {
            let mut payload = json!({"channel": destination, "text": chunk});
            if message.content_type == "markdown" {
                payload["blocks"] = json!([{
                    "type": "section",
                    "text": {"type": "mrkdwn", "text": chunk},
                }]);
            }
            last = post_message(&client, &self.rate_limit, payload, thread(message)).await?;
        }
        Ok(last)
    }
}

impl Default for SlackAdapter {
    fn default() -> Self {
        Self::new()
    }
}

impl ChannelAdapter for SlackAdapter {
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
        Box::pin(self.authenticate(channel, secrets))
    }

    fn disconnect(&self) -> AdapterCall<'_, ()> {
        Box::pin(async {
            self.invalidate_connection();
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
                    let bot_user_id = self.connection().bot_user_id.clone();
                    inbound::decode(payload, bot_user_id.as_deref())
                }
                InboundDelivery::Poll => Ok(Vec::new()),
            }
        })
    }

    fn acknowledge<'a>(&'a self, _stored: &'a [InboundMessage]) -> AdapterCall<'a, ()> {
        Box::pin(async { Ok(()) })
    }

    fn outbound<'a>(&'a self, message: &'a OutboundMessage) -> AdapterCall<'a, Option<String>> {
        Box::pin(self.send_message(message))
    }

    fn send_attachment<'a>(
        &'a self,
        message: &'a OutboundMessage,
        attachment: &'a OutboundAttachment,
        bytes: &'a [u8],
    ) -> AdapterCall<'a, Option<String>> {
        Box::pin(async {
            let client = self.client()?;
            upload::send(
                &client,
                &self.rate_limit,
                &self.upload_origin,
                message,
                attachment,
                bytes,
            )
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

fn auth_error(error: PlatformHttpError) -> AdapterError {
    match error.failure {
        Failure::Status {
            status: 401 | 403, ..
        } => AdapterError::Config("Slack auth.test refused credentials".into()),
        _ => error.into(),
    }
}

fn destination(message: &OutboundMessage) -> Result<&str, AdapterError> {
    if message.platform_destination.is_empty() {
        return Err(AdapterError::Config("Slack destination is required".into()));
    }
    Ok(&message.platform_destination)
}

fn thread(message: &OutboundMessage) -> Option<&str> {
    message
        .platform_thread_id
        .as_deref()
        .filter(|id| !id.is_empty())
}

fn parse_blocks(content: &str) -> Result<Vec<Value>, AdapterError> {
    let blocks: Vec<Value> = serde_json::from_str(content).map_err(|_| {
        AdapterError::Config("Slack Block Kit content must be a valid JSON array".into())
    })?;
    if blocks.iter().any(|block| block.get("type").is_none()) {
        return Err(AdapterError::Config(
            "Slack Block Kit block requires a type".into(),
        ));
    }
    Ok(blocks)
}

async fn post_message(
    client: &PlatformHttp,
    rate_limit: &RateLimitReporter,
    mut payload: Value,
    thread: Option<&str>,
) -> Result<Option<String>, AdapterError> {
    if let Some(thread) = thread {
        payload["thread_ts"] = json!(thread);
    }
    let data = client
        .send(
            Method::POST,
            "chat.postMessage",
            &|wait| rate_limit.report(wait),
            |request| request.json(&payload),
        )
        .await?
        .json(PLATFORM)?;
    if data.get("ok").and_then(Value::as_bool) != Some(true) {
        return Err(AdapterError::Platform(
            "Slack chat.postMessage refused".into(),
        ));
    }
    match data.get("ts") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(ts)) => Ok(Some(ts.clone())),
        _ => Err(AdapterError::Platform(
            "invalid Slack message timestamp".into(),
        )),
    }
}
