//! Twilio SMS and MMS on the communications adapter contract.

use std::net::SocketAddr;
use std::num::NonZeroUsize;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use reqwest::{Method, header::CONTENT_TYPE};
use serde_json::{Map, Value};
use unicode_properties::{GeneralCategory, UnicodeGeneralCategory};

use crate::adapter::{
    AdapterCall, AdapterError, ChannelAdapter, FetchedAttachment, InboundAttachment,
    InboundDelivery, InboundMessage, OutboundAttachment, OutboundMessage, PlatformIdentity,
    RateLimitReporter, RateLimitSink, SecretLookup,
};
use crate::message_chunks::chunk_message;
use crate::model::ChannelConfig;
use crate::platform_http::PlatformHttp;

const PLATFORM: &str = "Twilio";
const TWILIO_ORIGIN: &str = "https://api.twilio.com";
const IDLE_TIMEOUT: Duration = Duration::from_secs(30);
const SMS_LIMIT: NonZeroUsize = NonZeroUsize::new(1600).expect("positive SMS limit");
// CPython's default decimal conversion limit for int().
const MAX_MEDIA_COUNT_DIGITS: usize = 4300;

struct Connection {
    http: PlatformHttp,
    sender: Sender,
}

enum Sender {
    Number(String),
    MessagingService(String),
}

impl Sender {
    fn field(&self) -> (&'static str, &str) {
        match self {
            Self::Number(number) => ("From", number),
            Self::MessagingService(sid) => ("MessagingServiceSid", sid),
        }
    }
}

/// A dormant Twilio adapter. The webhook ingress verifies pushes before calling it.
pub struct SmsAdapter {
    loopback: Option<SocketAddr>,
    connection: Mutex<Option<Arc<Connection>>>,
    rate_limit: RateLimitReporter,
}

impl SmsAdapter {
    /// Uses Twilio's HTTPS API origin.
    pub fn new() -> Self {
        Self {
            loopback: None,
            connection: Mutex::new(None),
            rate_limit: RateLimitReporter::default(),
        }
    }

    /// Points an integration test at a loopback platform server.
    #[doc(hidden)]
    pub fn with_loopback(address: SocketAddr) -> Result<Self, AdapterError> {
        if !address.ip().is_loopback() {
            return Err(AdapterError::Config(
                "Twilio test address must be loopback".into(),
            ));
        }
        Ok(Self {
            loopback: Some(address),
            ..Self::new()
        })
    }

    fn open(
        &self,
        channel: &ChannelConfig,
        secrets: &dyn SecretLookup,
    ) -> Result<(), AdapterError> {
        let token = setting(channel, "auth_token")
            .map(|reference| reference.strip_prefix("$secret:").unwrap_or(reference))
            .filter(|name| !name.is_empty())
            .and_then(|name| secrets.resolve(name))
            .filter(|value| !value.is_empty())
            .ok_or_else(|| AdapterError::Config("Twilio auth token is required".into()))?;
        let account_sid = setting(channel, "account_sid")
            .filter(|sid| {
                sid.bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
            })
            .ok_or_else(|| {
                AdapterError::Config(
                    "Twilio account_sid must be a valid account path segment".into(),
                )
            })?;
        let sender = if let Some(sid) = setting(channel, "messaging_service_sid") {
            Sender::MessagingService(sid.to_owned())
        } else {
            let number = setting(channel, "from_number").ok_or_else(|| {
                AdapterError::Config("Twilio requires from_number or messaging_service_sid".into())
            })?;
            Sender::Number(number.to_owned())
        };
        let origin = self
            .loopback
            .map_or_else(|| TWILIO_ORIGIN.to_owned(), |addr| format!("http://{addr}"));
        let root = format!("{origin}/2010-04-01/Accounts/{account_sid}/");
        let credential = format!(
            "Basic {}",
            STANDARD.encode(format!("{account_sid}:{token}"))
        );
        let http = PlatformHttp::new(PLATFORM, &root, Some(&credential), IDLE_TIMEOUT)?;
        *self
            .connection
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(Connection { http, sender }));
        Ok(())
    }

    fn connected(&self) -> Result<Arc<Connection>, AdapterError> {
        self.connection
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .ok_or_else(|| AdapterError::Config("Twilio adapter is not connected".into()))
    }
}

impl Default for SmsAdapter {
    fn default() -> Self {
        Self::new()
    }
}

impl ChannelAdapter for SmsAdapter {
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
            *self
                .connection
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = None;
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
                    Ok(parse_form(payload)?.into_iter().collect())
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
            let mut last_sid = None;
            for chunk in chunk_message(&message.content, SMS_LIMIT) {
                let sid = connection
                    .post(
                        &self.rate_limit,
                        &message.platform_destination,
                        Some(&chunk),
                        None,
                    )
                    .await?;
                last_sid = match sid {
                    Value::String(sid) => Some(sid),
                    Value::Null => None,
                    _ => return Err(invalid_sid()),
                };
            }
            Ok(last_sid)
        })
    }

    fn send_attachment<'a>(
        &'a self,
        message: &'a OutboundMessage,
        attachment: &'a OutboundAttachment,
        _bytes: &'a [u8],
    ) -> AdapterCall<'a, Option<String>> {
        Box::pin(async move {
            let connection = self.connected()?;
            let url = attachment
                .platform_url
                .as_deref()
                .filter(|url| !url.is_empty())
                .ok_or_else(|| {
                    AdapterError::Platform(
                        "Twilio MMS requires a publicly accessible platform_url".into(),
                    )
                })?;
            let body = (!message.content.is_empty()).then_some(message.content.as_str());
            let sid = connection
                .post(
                    &self.rate_limit,
                    &message.platform_destination,
                    body,
                    Some(url),
                )
                .await?;
            let sid = match sid {
                Value::String(sid) => sid,
                Value::Null => "None".to_owned(),
                Value::Bool(true) => "True".to_owned(),
                Value::Bool(false) => "False".to_owned(),
                Value::Number(number) => number.to_string(),
                _ => return Err(invalid_sid()),
            };
            Ok(Some(sid))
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
        to: &str,
        body: Option<&str>,
        media_url: Option<&str>,
    ) -> Result<Value, AdapterError> {
        let payload = {
            let mut fields = form_urlencoded::Serializer::new(String::new());
            let (field, sender) = self.sender.field();
            fields.append_pair("To", to).append_pair(field, sender);
            if let Some(url) = media_url {
                fields.append_pair("MediaUrl", url);
            }
            if let Some(body) = body {
                fields.append_pair("Body", body);
            }
            fields.finish()
        };
        let answer = self
            .http
            .send(
                Method::POST,
                "Messages.json",
                &|wait| rate_limit.report(wait),
                |request| {
                    request
                        .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
                        .body(payload.clone())
                },
            )
            .await?;
        let mut value = answer.json(PLATFORM)?;
        value
            .as_object_mut()
            .and_then(|reply| reply.remove("sid"))
            .ok_or_else(invalid_sid)
    }
}

fn invalid_sid() -> AdapterError {
    AdapterError::Platform("Twilio returned no valid message SID".into())
}

fn setting<'a>(channel: &'a ChannelConfig, key: &str) -> Option<&'a str> {
    channel
        .config_json
        .get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
}

fn parse_form(payload: &[u8]) -> Result<Option<InboundMessage>, AdapterError> {
    // Python decodes the raw bytes strictly before parsing percent-encoded fields.
    std::str::from_utf8(payload).map_err(|_| AdapterError::Malformed)?;
    let mut metadata: Map<String, Value> = form_urlencoded::parse(payload)
        .into_owned()
        .map(|(key, value)| (key, Value::String(value)))
        .collect();
    let Some(from) = form_field(&metadata, "From")
        .filter(|from| !from.is_empty())
        .map(str::to_owned)
    else {
        return Ok(None);
    };
    let content = form_field(&metadata, "Body").unwrap_or_default().to_owned();
    if content.is_empty() && !form_field(&metadata, "NumMedia").is_some_and(positive_media_count) {
        return Ok(None);
    }
    let sid = form_field(&metadata, "MessageSid").map(str::to_owned);
    let keyword = content
        .trim_matches(|ch: char| ch.is_whitespace() || matches!(ch, '\u{1c}'..='\u{1f}'))
        .to_uppercase();
    let action = match keyword.as_str() {
        "STOP" | "UNSUBSCRIBE" | "CANCEL" | "END" | "QUIT" => Value::from("opt_out"),
        "START" | "UNSTOP" | "YES" => Value::from("opt_in"),
        _ => Value::Null,
    };
    metadata.insert("opt_out_action".to_owned(), action);
    metadata.insert("platform_channel_id".to_owned(), Value::from(from.as_str()));
    metadata.insert("external_username".to_owned(), Value::from(from.as_str()));
    Ok(Some(InboundMessage {
        content,
        content_type: "text".to_owned(),
        platform_message_id: sid,
        platform_thread_id: None,
        platform_destination: from.clone(),
        sender: Some(PlatformIdentity {
            platform_user_id: from.clone(),
            display_name: Some(from),
        }),
        attachments: Vec::new(),
        metadata,
    }))
}

fn form_field<'a>(metadata: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    metadata.get(key).and_then(Value::as_str)
}

/// Python accepts Unicode decimal digits and underscores between digits. Only the sign
/// and the presence of a nonzero digit matter, so a valid large count never overflows.
fn positive_media_count(count: &str) -> bool {
    let count = count.trim();
    let count = count.strip_prefix('+').unwrap_or(count);
    let mut digits = 0;
    let mut previous_digit = false;
    let mut positive = false;
    for ch in count.chars() {
        if ch == '_' && previous_digit {
            previous_digit = false;
            continue;
        }
        let Some(nonzero) = nonzero_decimal(ch) else {
            return false;
        };
        digits += 1;
        if digits > MAX_MEDIA_COUNT_DIGITS {
            return false;
        }
        previous_digit = true;
        positive |= nonzero;
    }
    previous_digit && positive
}

fn nonzero_decimal(ch: char) -> Option<bool> {
    if ch.is_ascii() {
        return ch.to_digit(10).map(|digit| digit != 0);
    }
    if ch.general_category() != GeneralCategory::DecimalNumber {
        return None;
    }
    // Decimal sets are consecutive zero-through-nine blocks, sometimes adjacent.
    let codepoint = u32::from(ch);
    let mut first = codepoint;
    while char::from_u32(first - 1)
        .is_some_and(|ch| ch.general_category() == GeneralCategory::DecimalNumber)
    {
        first -= 1;
    }
    Some(!(codepoint - first).is_multiple_of(10))
}
