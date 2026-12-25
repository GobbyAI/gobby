//! `POST` and `GET /api/comms/webhooks/{channel_name}`
//! (`src/gobby/servers/routes/communications.py`, `receive_webhook` and `verify_webhook`) with
//! `InboundCommunications.handle_webhook` (`src/gobby/communications/inbound.py`).
//!
//! The route is dormant: [`webhook_router`] is not mounted, so Python answers the rows until
//! the cut.
//!
//! Order of a `POST`: no service, 503 [`MANAGER_UNAVAILABLE`]; an inactive channel, 400; the
//! body, bounded in size and time; the platform's signature, checked here by channel type; and
//! only then the adapter, so nothing unauthenticated is parsed and no callback is consumed. A
//! `url_verification` message answers its text and an `interaction_ping` its JSON, unstored.
//! Other messages go to the [`InboundSink`] and are acknowledged, in a task of their own, so a
//! platform that hangs up cannot interrupt them. `GET` echoes its challenge, as Python does,
//! without a channel lookup.
//!
//! Named differences from Python:
//! - COORD-26924-D1: Python bounds nothing. A body over [`MAX_BODY_KEY`] answers 413, one not
//!   received within [`READ_TIMEOUT_KEY`] 408, and a webhook arriving while
//!   [`MAX_VERIFICATIONS_KEY`] signature checks run 503.
//! - COORD-26924-D2: Twilio's signed URL comes only from the channel's `webhook_url` or
//!   `communications.webhook_base_url`. Python also believes two request headers.
//! - COORD-26924-D3: a channel type without a webhook signature answers 400. Python's
//!   `gobby_chat` raises `NotImplementedError` there and answers 500.
//! - COORD-26924-D4: a payload that cannot be read after its signature verified answers 400, as
//!   in Python, but always with [`MALFORMED_PAYLOAD`]: Python answers its `ValueError`'s own
//!   text. It applies when the adapter reports [`AdapterError::Malformed`]; Telegram's parser,
//!   like Python's, reads undecodable JSON as no messages. Every other failure answers the
//!   fixed 500: a sink's, whose error does not say whether Python would have raised a
//!   `ValueError`, and an adapter's [`AdapterError::Config`], also when its own signature check
//!   refuses what this route's accepted. Python has no second check.
//! - COORD-26924-D5: work after the signature check is shielded from the request's
//!   cancellation. Python awaits it in the handler.
//! - COORD-26924-D6: an inactive channel is refused before the body is read. Python reads the
//!   body first.
//! - COORD-26924-D7: `HEAD` is answered as `GET` without its body. Python answers 405.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, SystemTime};

use axum::Router;
use axum::body::Body;
use axum::extract::{Path, Request};
use axum::http::header::CONTENT_TYPE;
use axum::http::{HeaderMap, HeaderValue, Response, StatusCode};
use axum::routing::get;
use gobby_core::family::ConfigEpoch;
use serde_json::{Value, json};
use tokio::runtime::Handle;
use tokio::sync::watch;
use uuid::Uuid;

use crate::adapter::{AdapterError, InboundDelivery, SecretLookup};
use crate::attachment_send::http::{
    ReadFailure, UNREADABLE_BODY, detail, json_response, read_limited,
};
use crate::attachment_send::positive_setting;
use crate::model::ChannelConfig;
use crate::polling::InboundSink;
use crate::runtime::{ActiveChannel, ActiveChannels, python_repr};
use crate::teams::teams_app_id;
use crate::teams_webhook::{TeamsKeySource, TeamsWebhookVerifier};
use crate::telegram_adapter::resolve_reference;
use crate::webhook::{
    WEBHOOK_VERIFICATION_TIMEOUT, WebhookRefusal, verify_discord, verify_slack, verify_telegram,
    verify_twilio, verify_webhook,
};

pub use crate::attachment_send::MANAGER_UNAVAILABLE;

pub const WEBHOOK_PATH: &str = "/api/comms/webhooks/{channel_name}";

/// The largest webhook body, in bytes.
pub const MAX_BODY_KEY: &str = "communications.webhook_max_body_bytes";

/// How long a webhook's body may take to arrive, in seconds.
pub const READ_TIMEOUT_KEY: &str = "communications.webhook_read_timeout_seconds";

/// How many webhook signature checks may run at once.
pub const MAX_VERIFICATIONS_KEY: &str = "communications.webhook_max_verifications";

/// The public base URL the platforms post to.
pub const BASE_URL_KEY: &str = "communications.webhook_base_url";

/// The 503 text while every signature check is taken.
pub const VERIFICATIONS_BUSY: &str = "Too many webhook verifications in progress";

/// The 400 text for a verified payload that cannot be read, the text Python's JSON platforms
/// raise.
pub const MALFORMED_PAYLOAD: &str = "Invalid JSON payload";

/// The original Teams request after verification for the selected channel and app.
/// Only this module can issue the delivery. The JWT binds the Activity's service URL.
pub struct VerifiedTeamsDelivery<'a> {
    payload: &'a [u8],
    headers: &'a [(String, String)],
    channel_id: Uuid,
    app_id: &'a str,
}

impl<'a> VerifiedTeamsDelivery<'a> {
    pub(crate) fn into_pushed(self) -> InboundDelivery<'a> {
        InboundDelivery::Pushed {
            payload: self.payload,
            headers: self.headers,
        }
    }

    pub(crate) fn payload_for(&self, channel_id: Uuid, app_id: &str) -> Option<&'a [u8]> {
        (self.channel_id == channel_id && self.app_id == app_id).then_some(self.payload)
    }
}

/// What the webhook route works with.
pub struct WebhookIngress {
    channels: Arc<dyn ActiveChannels>,
    sink: Arc<dyn InboundSink>,
    secrets: Arc<dyn SecretLookup>,
    teams_keys: Arc<dyn TeamsKeySource>,
    clock: fn() -> SystemTime,
    /// One verifier for each Teams bot, since it keeps the keys it fetched.
    teams: Mutex<HashMap<String, Arc<TeamsWebhookVerifier>>>,
    /// How many signature checks are running, timed-out ones included.
    checks: Arc<AtomicUsize>,
}

impl WebhookIngress {
    /// `clock` answers the current time, which the signature checks compare timestamps with.
    pub fn new(
        channels: Arc<dyn ActiveChannels>,
        sink: Arc<dyn InboundSink>,
        secrets: Arc<dyn SecretLookup>,
        teams_keys: Arc<dyn TeamsKeySource>,
        clock: fn() -> SystemTime,
    ) -> Self {
        Self {
            channels,
            sink,
            secrets,
            teams_keys,
            clock,
            teams: Mutex::default(),
            checks: Arc::default(),
        }
    }

    /// Whether a non-Teams platform signed this request, by the channel's type.
    fn verifies(
        &self,
        channel: &ChannelConfig,
        base_url: Option<&str>,
        payload: &[u8],
        headers: &[(String, String)],
        secret: &str,
    ) -> bool {
        match channel.channel_type.as_str() {
            "slack" => {
                let secret = self.secret_or(secret, channel, "signing_secret");
                verify_slack(payload, headers, &secret, (self.clock)())
            }
            "telegram" => verify_telegram(headers, secret),
            "discord" => verify_discord(payload, headers, secret),
            // A URL is always given here, so the verifier never reads one from the headers.
            "sms" => signed_url(channel, base_url).is_some_and(|url| {
                let token = self.secret_or(secret, channel, "auth_token");
                verify_twilio(payload, headers, &token, Some(&url))
            }),
            _ => false,
        }
    }

    /// Python's `secret or self._<key>`: the webhook secret, else the one the channel's
    /// configuration names.
    fn secret_or(&self, secret: &str, channel: &ChannelConfig, key: &str) -> String {
        if secret.is_empty() {
            self.setting(channel, key).unwrap_or_default()
        } else {
            secret.to_owned()
        }
    }

    /// A channel setting that may be a `$secret:` reference, when it is not empty.
    fn setting(&self, channel: &ChannelConfig, key: &str) -> Option<String> {
        let value = channel.config_json.get(key)?.as_str()?;
        resolve_reference(value, self.secrets.as_ref()).filter(|value| !value.is_empty())
    }

    fn teams_verifier(&self, app_id: &str) -> Arc<TeamsWebhookVerifier> {
        let mut verifiers = self.teams.lock().unwrap_or_else(PoisonError::into_inner);
        let verifier = verifiers
            .entry(app_id.to_owned())
            .or_insert_with_key(|app_id| {
                Arc::new(TeamsWebhookVerifier::new(
                    app_id,
                    Arc::clone(&self.teams_keys),
                ))
            });
        Arc::clone(verifier)
    }
}

/// The URL Twilio signed: the channel's own, else the daemon's public one.
fn signed_url(channel: &ChannelConfig, base_url: Option<&str>) -> Option<String> {
    channel
        .config_json
        .get("webhook_url")
        .and_then(Value::as_str)
        .filter(|url| !url.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            let base = base_url?.trim_end_matches('/');
            (!base.is_empty()).then(|| format!("{base}/api/comms/webhooks/{}", channel.name))
        })
}

/// One of the places for running signature checks, given back when dropped.
struct CheckPlace(Arc<AtomicUsize>);

impl CheckPlace {
    fn take(running: &Arc<AtomicUsize>, most: u64) -> Option<Self> {
        running
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |count| {
                u64::try_from(count)
                    .is_ok_and(|count| count < most)
                    .then_some(count + 1)
            })
            .ok()?;
        Some(Self(Arc::clone(running)))
    }
}

impl Drop for CheckPlace {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// One reading of the configuration, for a whole request.
struct Settings {
    max_body: u64,
    read_seconds: u64,
    max_checks: u64,
    base_url: Option<String>,
}

impl Settings {
    fn read(epoch: &ConfigEpoch) -> Option<Self> {
        Some(Self {
            max_body: positive_setting(epoch, MAX_BODY_KEY)?,
            read_seconds: positive_setting(epoch, READ_TIMEOUT_KEY)?,
            max_checks: positive_setting(epoch, MAX_VERIFICATIONS_KEY)?,
            base_url: epoch
                .active_values
                .get(BASE_URL_KEY)
                .and_then(Value::as_str)
                .map(str::to_owned),
        })
    }
}

/// The webhook rows. No `ingress` is Python's missing communications manager.
pub fn webhook_router<S: Clone + Send + Sync + 'static>(
    ingress: Option<Arc<WebhookIngress>>,
    config: watch::Receiver<ConfigEpoch>,
) -> Router<S> {
    let receive = move |Path(name): Path<String>, request: Request| {
        let (ingress, config) = (ingress.clone(), config.clone());
        async move {
            match ingress {
                Some(ingress) => receive_webhook(&ingress, &config, name, request).await,
                None => detail(StatusCode::SERVICE_UNAVAILABLE, MANAGER_UNAVAILABLE),
            }
        }
    };
    Router::new().route(WEBHOOK_PATH, get(echo_challenge).post(receive))
}

/// Python's `verify_webhook`: the caller's own text back, since the platforms ask for it.
async fn echo_challenge(request: Request) -> Response<Body> {
    let query = request.uri().query().unwrap_or_default();
    // A repeated name keeps its last value, and an empty one counts as absent.
    let value = |wanted: &str| {
        form_urlencoded::parse(query.as_bytes())
            .filter(|(name, _)| name == wanted)
            .last()
            .map(|(_, value)| value.into_owned())
            .filter(|value| !value.is_empty())
    };
    text(
        value("validationToken")
            .or_else(|| value("challenge"))
            .unwrap_or_else(|| "ok".to_owned()),
    )
}

async fn receive_webhook(
    ingress: &Arc<WebhookIngress>,
    config: &watch::Receiver<ConfigEpoch>,
    name: String,
    request: Request,
) -> Response<Body> {
    let Some(channel) = ingress.channels.active_channel(&name) else {
        let name = python_repr(&name);
        return detail(
            StatusCode::BAD_REQUEST,
            &format!("Channel {name} not found or not active"),
        );
    };
    let Some(settings) = Settings::read(&config.borrow()) else {
        return failed(&name, "communications.webhook_settings");
    };
    let (parts, body) = request.into_parts();
    let reading = read_limited(body, settings.max_body);
    let limit = Duration::from_secs(settings.read_seconds);
    let payload = match tokio::time::timeout(limit, reading).await {
        Ok(Ok(payload)) => payload,
        Ok(Err(ReadFailure::OverLimit)) => {
            return detail(
                StatusCode::PAYLOAD_TOO_LARGE,
                &format!("body exceeds {} bytes", settings.max_body),
            );
        }
        Ok(Err(ReadFailure::Broken)) => return detail(StatusCode::BAD_REQUEST, UNREADABLE_BODY),
        Err(_) => {
            return detail(
                StatusCode::REQUEST_TIMEOUT,
                &format!("body not received within {} seconds", settings.read_seconds),
            );
        }
    };
    let headers = header_texts(&parts.headers);

    let Some(place) = CheckPlace::take(&ingress.checks, settings.max_checks) else {
        return detail(StatusCode::SERVICE_UNAVAILABLE, VERIFICATIONS_BUSY);
    };
    let teams_app = (channel.config.channel_type == "teams").then(|| Arc::new(OnceLock::new()));
    let check = {
        let teams_app = teams_app.clone();
        let (ingress, channel) = (Arc::clone(ingress), channel.config.clone());
        let (base_url, runtime) = (settings.base_url, Handle::current());
        move |payload: &[u8], headers: &[(String, String)], secret: &str| {
            // Held until the check ends, also when its request gave up on it.
            let _place = place;
            if let Some(verified_app) = teams_app {
                let Some(app_id) = teams_app_id(&channel, ingress.secrets.as_ref()) else {
                    return false;
                };
                let verifier = ingress.teams_verifier(&app_id);
                runtime.block_on(verifier.verify(payload, headers, (ingress.clock)()))
                    && verified_app.set(app_id).is_ok()
            } else {
                ingress.verifies(&channel, base_url.as_deref(), payload, headers, secret)
            }
        }
    };
    if let Err(refusal) = verify_webhook(
        &name,
        channel.config.webhook_secret.as_deref(),
        ingress.secrets.as_ref(),
        Some(&payload),
        &headers,
        WEBHOOK_VERIFICATION_TIMEOUT,
        check,
    )
    .await
    {
        return refused(&name, &refusal);
    }

    // A task of its own: a platform that hangs up drops this handler, but not the task.
    let delivery = tokio::spawn(deliver(
        Arc::clone(ingress),
        channel,
        name.clone(),
        payload,
        headers,
        teams_app.and_then(|verified_app| verified_app.get().cloned()),
    ));
    delivery
        .await
        .unwrap_or_else(|_| failed(&name, "communications.receive_webhook"))
}

/// Reads a verified webhook's messages, answers a platform's challenge, or stores and
/// acknowledges them.
async fn deliver(
    ingress: Arc<WebhookIngress>,
    channel: ActiveChannel,
    name: String,
    payload: Vec<u8>,
    headers: Vec<(String, String)>,
    teams_app: Option<String>,
) -> Response<Body> {
    match admits_verified_delivery(&ingress, &channel.config, &payload, teams_app.as_deref()) {
        Ok(true) => {}
        Ok(false) => return refused(&name, &WebhookRefusal::VerificationFailed(name.clone())),
        Err(_) => return malformed(&name),
    }
    let received = match teams_app.as_deref() {
        Some(app_id) => {
            channel
                .adapter
                .inbound_verified_teams(VerifiedTeamsDelivery {
                    payload: &payload,
                    headers: &headers,
                    channel_id: channel.config.id,
                    app_id,
                })
                .await
        }
        None => {
            channel
                .adapter
                .inbound(InboundDelivery::Pushed {
                    payload: &payload,
                    headers: &headers,
                })
                .await
        }
    };
    let messages = match received {
        Ok(messages) => messages,
        Err(AdapterError::Malformed) => return malformed(&name),
        Err(_) => return failed(&name, "communications.webhook_parse"),
    };
    for message in &messages {
        match message.content_type.as_str() {
            "url_verification" => return text(message.content.clone()),
            "interaction_ping" => {
                return match serde_json::from_str::<Value>(&message.content) {
                    Ok(answer) => json_response(StatusCode::OK, &answer),
                    Err(_) => malformed(&name),
                };
            }
            _ => {}
        }
    }
    let Ok(stored) = ingress
        .sink
        .handle_verified_inbound(&name, channel.config.id, messages)
        .await
    else {
        return failed(&name, "communications.webhook_store");
    };
    if !stored.is_empty() && channel.adapter.acknowledge(&stored).await.is_err() {
        return failed(&name, "communications.webhook_acknowledge");
    }
    json_response(
        StatusCode::OK,
        &json!({"status": "ok", "messages": stored.len()}),
    )
}

fn admits_verified_delivery(
    ingress: &WebhookIngress,
    channel: &ChannelConfig,
    payload: &[u8],
    verified_teams_app: Option<&str>,
) -> Result<bool, serde_json::Error> {
    let kind = channel.channel_type.as_str();
    if kind == "teams" {
        let Some(verified_app) = verified_teams_app else {
            return Ok(false);
        };
        let mut selected = false;
        for active in ingress.channels.active_channels() {
            if active.config.channel_type != "teams"
                || teams_app_id(&active.config, ingress.secrets.as_ref()).as_deref()
                    != Some(verified_app)
            {
                continue;
            }
            if active.config.id != channel.id {
                return Ok(false);
            }
            selected = true;
        }
        return Ok(selected);
    }
    let keys: &[&str] = match kind {
        "slack" => &["team_id", "api_app_id"],
        "discord" => &["application_id"],
        _ => return Ok(true),
    };
    let envelope = serde_json::from_slice::<Value>(payload)?;
    if kind == "slack" && envelope.get("type").and_then(Value::as_str) == Some("url_verification") {
        return Ok(true);
    }
    Ok(keys.iter().all(|key| {
        channel
            .config_json
            .get(*key)
            .and_then(Value::as_str)
            .is_some_and(|installed| {
                !installed.is_empty()
                    && envelope.get(*key).and_then(Value::as_str) == Some(installed)
            })
    }))
}

/// Python's `dict(request.headers)` values, which Starlette decodes as Latin-1. Repeated
/// headers stay, so that a verifier can refuse them.
fn header_texts(headers: &HeaderMap) -> Vec<(String, String)> {
    headers
        .iter()
        .map(|(name, value)| {
            let value = value.as_bytes().iter().copied().map(char::from).collect();
            (name.as_str().to_owned(), value)
        })
        .collect()
}

fn refused(channel: &str, refusal: &WebhookRefusal) -> Response<Body> {
    tracing::warn!(channel, "webhook refused");
    detail(StatusCode::BAD_REQUEST, &refusal.to_string())
}

fn malformed(channel: &str) -> Response<Body> {
    tracing::warn!(channel, "webhook payload could not be read");
    detail(StatusCode::BAD_REQUEST, MALFORMED_PAYLOAD)
}

/// Python's 500. The log names the step, never the error's text.
fn failed(channel: &str, operation: &'static str) -> Response<Body> {
    tracing::error!(channel, operation, "webhook processing failed");
    detail(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error")
}

fn text(content: String) -> Response<Body> {
    let mut response = Response::new(Body::from(content));
    response.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    response
}
