//! Slack's outbound external file upload.

use std::fmt;
use std::marker::PhantomData;
use std::net::IpAddr;
use std::time::Duration;

use reqwest::header::{CONTENT_TYPE, HeaderValue};
use reqwest::{Method, Url};
use serde::de::{IgnoredAny, MapAccess, Visitor};
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};

use super::{PLATFORM, destination, thread};
use crate::adapter::{AdapterError, OutboundAttachment, OutboundMessage, RateLimitReporter};
use crate::platform_http::{Answer, Chunk, PlatformHttp};

const UPLOAD_IDLE: Duration = Duration::from_secs(60);

pub(super) enum UploadOrigin {
    Slack,
    Loopback(Url),
}

impl UploadOrigin {
    pub(super) fn validate(&self, input: &str) -> Result<Url, AdapterError> {
        let refuse =
            || AdapterError::Platform("Slack returned an invalid upload destination".into());
        let url = parse_url(input).ok_or_else(refuse)?;
        let allowed = match self {
            Self::Slack => {
                url.scheme() == "https"
                    && url.host_str() == Some("files.slack.com")
                    && url.port_or_known_default() == Some(443)
            }
            Self::Loopback(root) => url.origin() == root.origin(),
        };
        if allowed { Ok(url) } else { Err(refuse()) }
    }
}

fn parse_url(input: &str) -> Option<Url> {
    if input
        .chars()
        .any(|c| c.is_control() || c.is_whitespace() || c == '\\')
    {
        return None;
    }
    let (_, suffix) = input.split_once("://")?;
    let authority = suffix.split(['/', '?', '#']).next()?;
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    let url = Url::parse(input).ok()?;
    (url.username().is_empty() && url.password().is_none() && url.fragment().is_none())
        .then_some(url)
}

pub(super) fn loopback_url(input: &str) -> Result<Url, AdapterError> {
    let invalid = || AdapterError::Config("Slack fake endpoint must be HTTP on loopback".into());
    let url = parse_url(input).ok_or_else(invalid)?;
    let ip = url
        .host_str()
        .and_then(|host| host.trim_matches(['[', ']']).parse::<IpAddr>().ok());
    if url.scheme() == "http" && url.port().is_some() && ip.is_some_and(|ip| ip.is_loopback()) {
        Ok(url)
    } else {
        Err(invalid())
    }
}

pub(super) async fn send(
    api: &PlatformHttp,
    rate_limit: &RateLimitReporter,
    upload_origin: &UploadOrigin,
    message: &OutboundMessage,
    attachment: &OutboundAttachment,
    bytes: &[u8],
) -> Result<Option<String>, AdapterError> {
    let destination = destination(message)?;
    let content_type = HeaderValue::from_str(&attachment.content_type)
        .map_err(|_| AdapterError::Config("Slack attachment content type is invalid".into()))?;
    // The allocation's length and the upload body both come from the admitted bytes.
    let bytes = Chunk::from(bytes.to_vec());
    let length = bytes.len().to_string();
    let allocation = post_form(
        api,
        rate_limit,
        "files.getUploadURLExternal",
        &[("filename", &attachment.filename), ("length", &length)],
    )
    .await?
    .json(PLATFORM)?;
    if allocation.get("ok").and_then(Value::as_bool) != Some(true) {
        return Err(AdapterError::Platform(
            "Slack files.getUploadURLExternal refused".into(),
        ));
    }
    let file_id = required_string(&allocation, "file_id")?;
    let url = upload_origin.validate(required_string(&allocation, "upload_url")?)?;
    let media = PlatformHttp::new(PLATFORM, url.as_str(), None, UPLOAD_IDLE)?;
    // Python sends PUT. Keep that wire behavior until the post-port provider test.
    media
        .send(
            Method::PUT,
            "",
            &|wait| rate_limit.report(wait),
            |request| {
                request
                    .header(CONTENT_TYPE, &content_type)
                    .body(bytes.clone())
            },
        )
        .await?;

    let files = json!([{"id": file_id, "title": attachment.filename}]).to_string();
    let mut fields = vec![("files", files.as_str()), ("channel_id", destination)];
    if let Some(thread) = thread(message) {
        fields.push(("thread_ts", thread));
    }
    if !message.content.is_empty() {
        fields.push(("initial_comment", &message.content));
    }
    let answer = post_form(api, rate_limit, "files.completeUploadExternal", &fields).await?;
    completion_timestamp(&answer.body)
}

async fn post_form(
    api: &PlatformHttp,
    rate_limit: &RateLimitReporter,
    path: &str,
    fields: &[(&str, &str)],
) -> Result<Answer, AdapterError> {
    let body = form_urlencoded::Serializer::new(String::new())
        .extend_pairs(fields)
        .finish();
    Ok(api
        .send(
            Method::POST,
            path,
            &|wait| rate_limit.report(wait),
            |request| {
                request
                    .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(body.clone())
            },
        )
        .await?)
}

fn required_string<'a>(value: &'a Value, field: &str) -> Result<&'a str, AdapterError> {
    value
        .get(field)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| AdapterError::Platform("invalid Slack upload allocation response".into()))
}

fn completion_timestamp(body: &[u8]) -> Result<Option<String>, AdapterError> {
    let response: Completion = serde_json::from_slice(body)
        .map_err(|_| AdapterError::Platform("invalid Slack upload completion response".into()))?;
    if !response.ok {
        return Err(AdapterError::Platform(
            "Slack files.completeUploadExternal refused".into(),
        ));
    }
    let first_share = response
        .files
        .into_iter()
        .next()
        .and_then(|file| file.shares)
        .into_iter()
        .flat_map(|shares| shares.0)
        .flat_map(|channels| channels.0)
        .find_map(|shares| shares.into_iter().next());
    match first_share.map(|share| share.ts) {
        None => Ok(None),
        Some(Value::Null) => Ok(Some("None".into())),
        Some(Value::String(ts)) => Ok(Some(ts)),
        Some(Value::Number(ts)) => Ok(Some(ts.to_string())),
        _ => Err(AdapterError::Platform(
            "invalid Slack upload timestamp".into(),
        )),
    }
}

#[derive(Deserialize)]
struct Completion {
    ok: bool,
    #[serde(default)]
    files: Vec<UploadedFile>,
}

#[derive(Deserialize)]
struct UploadedFile {
    shares: Option<OrderedValues<OrderedValues<Vec<Share>>>>,
}

#[derive(Deserialize)]
struct Share {
    #[serde(default)]
    ts: Value,
}

/// Python selects the first nonempty share list using the order delivered by Slack.
struct OrderedValues<T>(Vec<T>);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for OrderedValues<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct OrderedVisitor<T>(PhantomData<T>);

        impl<'de, T: Deserialize<'de>> Visitor<'de> for OrderedVisitor<T> {
            type Value = OrderedValues<T>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a Slack share map")
            }

            fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
                let mut values = Vec::new();
                while let Some((_, value)) = map.next_entry::<IgnoredAny, T>()? {
                    values.push(value);
                }
                Ok(OrderedValues(values))
            }
        }

        deserializer.deserialize_map(OrderedVisitor(PhantomData))
    }
}
