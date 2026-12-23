//! `/api/comms/webhooks/{channel_name}` answers as Python's routes do
//! (`src/gobby/servers/routes/communications.py`, `receive_webhook` and `verify_webhook`),
//! refuses an unauthenticated webhook before its adapter sees it, and bounds what a stranger
//! can make it do. The route reads no database. The Slack round trip also uses the real adapter.

use std::collections::HashMap;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::task::Poll;
use std::time::{Duration, SystemTime};

use anyhow::{Context as _, Result};
use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::http::{Method, Request, StatusCode};
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use gobby_comms::adapter::{
    AdapterCall, AdapterError, ChannelAdapter, FetchedAttachment, InboundAttachment,
    InboundDelivery, InboundMessage, OutboundAttachment, OutboundMessage, SecretLookup,
};
use gobby_comms::model::ChannelConfig;
use gobby_comms::polling::{InboundSink, SinkError};
use gobby_comms::runtime::{ActiveChannel, ActiveChannels};
use gobby_comms::slack::SlackAdapter;
use gobby_comms::teams_webhook::TeamsKeySource;
use gobby_comms::webhook_ingress::{
    BASE_URL_KEY, MALFORMED_PAYLOAD, MANAGER_UNAVAILABLE, MAX_BODY_KEY, MAX_VERIFICATIONS_KEY,
    READ_TIMEOUT_KEY, VERIFICATIONS_BUSY, WebhookIngress, webhook_router,
};
use gobby_core::family::{ConfigEpoch, ConfigEpochPublisher, config_channel};
use gobby_core::route_family::BoxFut;
use hmac::{Hmac, Mac as _};
use ring::signature::{Ed25519KeyPair, KeyPair as _};
use serde_json::{Map, Value, json};
use sha1::Sha1;
use sha2::Sha256;
use tokio::sync::Notify;
use tower_service::Service as _;
use uuid::Uuid;

const SLACK_SECRET: &str = "synthetic-slack-secret";
const TELEGRAM_SECRET: &str = "synthetic-telegram-secret";
const TWILIO_TOKEN: &str = "synthetic-twilio-token";
const TWILIO_URL: &str = "https://sms.test/hook";
const TWILIO_FORM: &str = "Body=hi+there&From=%2B15550001";
/// `TWILIO_FORM`'s decoded parameters, sorted by name, as Twilio signs them.
const TWILIO_SIGNED: &str = "Bodyhi thereFrom+15550001";
const DISCORD_BODY: &str = r#"{"type":1,"application_id":"fixture-discord-app"}"#;
const SLACK_EVENT: &str =
    r#"{"type":"event_callback","team_id":"T_INSTALL","api_app_id":"A_INSTALL"}"#;
/// Text the adapter, the sink and the key source fail with; no answer may carry it.
const PRIVATE: &str = "synthetic private detail";

fn slack_time() -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000)
}

/// The Teams fixture's time.
fn teams_time() -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(1_766_000_000)
}

type Headers = Vec<(&'static str, String)>;

#[derive(Default)]
struct FakeAdapter {
    replies: Mutex<Option<Result<Vec<InboundMessage>, AdapterError>>>,
    bodies: Mutex<Vec<Vec<u8>>>,
    acknowledged: AtomicUsize,
    acknowledge_calls: AtomicUsize,
    acknowledge_fails: AtomicBool,
}

impl ChannelAdapter for FakeAdapter {
    fn supports_webhooks(&self) -> bool {
        true
    }

    fn supports_polling(&self) -> bool {
        false
    }

    fn connect<'a>(
        &'a self,
        _channel: &'a ChannelConfig,
        _secrets: &'a dyn SecretLookup,
    ) -> AdapterCall<'a, ()> {
        Box::pin(async { Ok(()) })
    }

    fn disconnect(&self) -> AdapterCall<'_, ()> {
        Box::pin(async { Ok(()) })
    }

    fn inbound<'a>(
        &'a self,
        delivery: InboundDelivery<'a>,
    ) -> AdapterCall<'a, Vec<InboundMessage>> {
        Box::pin(async move {
            let InboundDelivery::Pushed { payload, .. } = delivery else {
                return Err(AdapterError::Unsupported);
            };
            self.bodies
                .lock()
                .expect("the bodies")
                .push(payload.to_vec());
            self.replies
                .lock()
                .expect("the replies")
                .clone()
                .unwrap_or_else(|| Ok(vec![message("text", "hello")]))
        })
    }

    fn acknowledge<'a>(&'a self, stored: &'a [InboundMessage]) -> AdapterCall<'a, ()> {
        Box::pin(async {
            self.acknowledge_calls.fetch_add(1, Ordering::SeqCst);
            self.acknowledged.fetch_add(stored.len(), Ordering::SeqCst);
            if self.acknowledge_fails.load(Ordering::SeqCst) {
                return Err(AdapterError::Platform(PRIVATE.to_owned()));
            }
            Ok(())
        })
    }

    fn outbound<'a>(&'a self, _message: &'a OutboundMessage) -> AdapterCall<'a, Option<String>> {
        Box::pin(async { Err(AdapterError::Unsupported) })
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
        _into: &'a std::path::Path,
        _max_bytes: u64,
    ) -> AdapterCall<'a, FetchedAttachment> {
        Box::pin(async { Err(AdapterError::Unsupported) })
    }
}

fn message(content_type: &str, content: &str) -> InboundMessage {
    InboundMessage {
        content: content.to_owned(),
        content_type: content_type.to_owned(),
        platform_message_id: None,
        platform_thread_id: None,
        platform_destination: String::new(),
        sender: None,
        attachments: Vec::new(),
        metadata: Map::new(),
    }
}

#[derive(Default)]
struct FakeSink {
    batches: Mutex<Vec<(String, usize)>>,
    verified_channels: Mutex<Vec<Uuid>>,
    received: Mutex<Vec<InboundMessage>>,
    /// How many messages the sink answers; the batch itself when unset.
    answers: Mutex<Option<usize>>,
    fails: AtomicBool,
    /// Holds every batch until it is notified.
    gate: Mutex<Option<Arc<Notify>>>,
}

impl InboundSink for FakeSink {
    fn handle_verified_inbound<'a>(
        &'a self,
        channel_name: &'a str,
        channel_id: Uuid,
        messages: Vec<InboundMessage>,
    ) -> BoxFut<'a, Result<Vec<InboundMessage>, SinkError>> {
        self.verified_channels.lock().unwrap().push(channel_id);
        self.handle_inbound(channel_name, messages)
    }

    fn handle_inbound<'a>(
        &'a self,
        channel_name: &'a str,
        messages: Vec<InboundMessage>,
    ) -> BoxFut<'a, Result<Vec<InboundMessage>, SinkError>> {
        Box::pin(async move {
            self.batches
                .lock()
                .expect("the batches")
                .push((channel_name.to_owned(), messages.len()));
            self.received
                .lock()
                .expect("received messages")
                .extend_from_slice(&messages);
            let gate = self.gate.lock().expect("the gate").clone();
            if let Some(gate) = gate {
                gate.notified().await;
            }
            if self.fails.load(Ordering::SeqCst) {
                return Err(PRIVATE.into());
            }
            let answers = self.answers.lock().expect("the answers").take();
            Ok(match answers {
                Some(count) => vec![message("text", "hello"); count],
                None => messages,
            })
        })
    }

    fn idle<'a>(&'a self, _channel_name: &'a str) -> BoxFut<'a, Result<(), SinkError>> {
        Box::pin(async { Ok(()) })
    }
}

struct Channels(Mutex<HashMap<String, ActiveChannel>>);

impl ActiveChannels for Channels {
    fn active_channel(&self, name: &str) -> Option<ActiveChannel> {
        self.0.lock().expect("active channels").get(name).cloned()
    }

    fn active_channels(&self) -> Vec<ActiveChannel> {
        self.0
            .lock()
            .expect("active channels")
            .values()
            .cloned()
            .collect()
    }
}

struct Secrets;

impl SecretLookup for Secrets {
    fn resolve(&self, name: &str) -> Option<String> {
        match name {
            "slack_signing" => Some(SLACK_SECRET.to_owned()),
            "tg_hook" => Some(TELEGRAM_SECRET.to_owned()),
            "twilio_token" => Some(TWILIO_TOKEN.to_owned()),
            "teams_app" => teams_fixture()["app_id"].as_str().map(str::to_owned),
            _ => None,
        }
    }
}

/// The Bot Framework's keys. With a gate, a fetch reports its start and then blocks its
/// thread, so that no deadline can end it, until the gate opens.
#[derive(Default)]
struct Keys {
    gate: Option<Mutex<mpsc::Receiver<()>>>,
    started: AtomicUsize,
}

impl TeamsKeySource for Keys {
    fn fetch(&self) -> AdapterCall<'_, Value> {
        Box::pin(async {
            self.started.fetch_add(1, Ordering::SeqCst);
            if let Some(gate) = &self.gate {
                let _ = gate.lock().expect("the gate").recv();
            }
            Ok(teams_fixture()["key_set"].clone())
        })
    }
}

fn teams_fixture() -> Value {
    serde_json::from_str(include_str!("fixtures/teams_webhook.json")).expect("the fixture")
}

/// The recorded valid Teams request.
fn teams_request() -> Result<(Headers, String)> {
    let fixture = teams_fixture();
    let case = fixture["cases"]
        .as_array()
        .and_then(|cases| cases.iter().find(|case| case["name"] == "valid"))
        .context("the valid case")?;
    let text = |name: &str| case[name].as_str().context("a text");
    let token = format!(
        "{}{}.{}.{}",
        text("scheme")?,
        URL_SAFE_NO_PAD.encode(text("header")?),
        URL_SAFE_NO_PAD.encode(text("claims")?),
        text("signature")?,
    );
    Ok((vec![("authorization", token)], text("body")?.to_owned()))
}

fn slack_headers(body: &str) -> Headers {
    slack_headers_signed_with(SLACK_SECRET, body)
}

fn slack_headers_signed_with(secret: &str, body: &str) -> Headers {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("any key length");
    mac.update(format!("v0:1700000000:{body}").as_bytes());
    vec![
        ("x-slack-request-timestamp", "1700000000".to_owned()),
        (
            "x-slack-signature",
            format!("v0={}", hex::encode(mac.finalize().into_bytes())),
        ),
    ]
}

fn twilio_headers(url: &str) -> Headers {
    let mut mac = Hmac::<Sha1>::new_from_slice(TWILIO_TOKEN.as_bytes()).expect("any key length");
    mac.update(format!("{url}{TWILIO_SIGNED}").as_bytes());
    vec![(
        "x-twilio-signature",
        STANDARD.encode(mac.finalize().into_bytes()),
    )]
}

fn telegram_headers() -> Headers {
    vec![(
        "x-telegram-bot-api-secret-token",
        TELEGRAM_SECRET.to_owned(),
    )]
}

fn discord_key() -> Ed25519KeyPair {
    Ed25519KeyPair::from_seed_unchecked(&[47; 32]).expect("synthetic fixture key")
}

fn discord_headers(body: &str) -> Headers {
    let timestamp = "1700000000";
    let signed = format!("{timestamp}{body}");
    vec![
        (
            "x-signature-ed25519",
            hex::encode(discord_key().sign(signed.as_bytes()).as_ref()),
        ),
        ("x-signature-timestamp", timestamp.to_owned()),
    ]
}

struct Reply {
    status: StatusCode,
    content_type: String,
    text: String,
}

impl Reply {
    fn json(&self) -> Value {
        serde_json::from_str(&self.text).unwrap_or(Value::Null)
    }
}

fn assert_detail(reply: &Reply, status: StatusCode, detail: &str) {
    assert_eq!(
        (reply.status, reply.content_type.as_str(), reply.json()),
        (status, "application/json", json!({ "detail": detail }))
    );
}

fn assert_unverified(reply: &Reply, channel: &str) {
    assert_detail(
        reply,
        StatusCode::BAD_REQUEST,
        &format!("Webhook signature verification failed for channel '{channel}'"),
    );
}

fn assert_stored(reply: &Reply, count: usize) {
    assert_eq!(
        (reply.status, reply.json()),
        (StatusCode::OK, json!({"status": "ok", "messages": count}))
    );
}

/// One channel per type, named after it, all sharing one adapter.
struct Harness {
    router: Router,
    adapter: Arc<FakeAdapter>,
    sink: Arc<FakeSink>,
    channels: Arc<Channels>,
    keys: Arc<Keys>,
    config: Arc<ConfigEpochPublisher>,
}

impl Harness {
    fn new(settings: &[(&str, Value)]) -> Self {
        Self::build(settings, Keys::default(), slack_time)
    }

    fn build(settings: &[(&str, Value)], keys: Keys, clock: Clock) -> Self {
        Self::build_with_slack(settings, keys, clock, None)
    }

    fn build_with_slack(
        settings: &[(&str, Value)],
        keys: Keys,
        clock: Clock,
        slack: Option<SlackAdapter>,
    ) -> Self {
        let adapter = Arc::new(FakeAdapter::default());
        let channel = |kind: &str, secret: Option<&str>, config: Value| {
            let config = ChannelConfig {
                id: Uuid::new_v4(),
                channel_type: kind.to_owned(),
                name: kind.to_owned(),
                enabled: true,
                config_json: config.as_object().cloned().unwrap_or_default(),
                webhook_secret: secret.map(str::to_owned),
            };
            let adapter = Arc::clone(&adapter) as Arc<dyn ChannelAdapter>;
            (kind.to_owned(), ActiveChannel { config, adapter })
        };
        let slack_binding = json!({"team_id": "T_INSTALL", "api_app_id": "A_INSTALL"});
        let discord_key = hex::encode(discord_key().public_key().as_ref());
        let mut channels = HashMap::from([
            channel(
                "slack",
                Some("$secret:slack_signing"),
                slack_binding.clone(),
            ),
            channel("telegram", Some("$secret:tg_hook"), json!({})),
            channel(
                "discord",
                Some(&discord_key),
                json!({"application_id": "fixture-discord-app"}),
            ),
            channel("teams", None, json!({"app_id": "$secret:teams_app"})),
            channel(
                "sms",
                None,
                json!({"auth_token": "$secret:twilio_token", "webhook_url": TWILIO_URL}),
            ),
            channel("email", Some("any"), json!({})),
            channel("gobby_chat", Some("any"), json!({})),
            channel("unheard_of", Some("any"), json!({})),
        ]);
        if let Some(slack) = slack {
            channels.get_mut("slack").expect("Slack channel").adapter = Arc::new(slack);
        }
        for (name, secret) in [
            ("unresolved", "$secret:missing"),
            ("isn't", "$secret:missing"),
            ("can't", "$secret:slack_signing"),
        ] {
            let (_, mut slack) = channel("slack", Some(secret), slack_binding.clone());
            slack.config.name = name.to_owned();
            channels.insert(name.to_owned(), slack);
        }
        for (name, config) in [
            (
                "slack-own",
                json!({"signing_secret": "$secret:slack_signing", "team_id": "T_INSTALL", "api_app_id": "A_INSTALL"}),
            ),
            ("slack-bare", json!({})),
        ] {
            let (_, mut slack) = channel("slack", None, config);
            slack.config.name = name.to_owned();
            channels.insert(name.to_owned(), slack);
        }
        let (_, mut no_url) = channel("sms", None, json!({"auth_token": "$secret:twilio_token"}));
        no_url.config.name = "no-url".to_owned();
        channels.insert("no-url".to_owned(), no_url);

        let sink = Arc::new(FakeSink::default());
        let keys = Arc::new(keys);
        let channels = Arc::new(Channels(Mutex::new(channels)));
        let (publisher, config) = config_channel(epoch(1, settings));
        let ingress = Arc::new(WebhookIngress::new(
            Arc::clone(&channels) as Arc<dyn ActiveChannels>,
            Arc::clone(&sink) as Arc<dyn InboundSink>,
            Arc::new(Secrets),
            Arc::clone(&keys) as Arc<dyn TeamsKeySource>,
            clock,
        ));
        Self {
            router: webhook_router(Some(ingress), config),
            adapter,
            sink,
            channels,
            keys,
            config: publisher,
        }
    }

    fn reply_with(&self, reply: Result<Vec<InboundMessage>, AdapterError>) {
        *self.adapter.replies.lock().expect("the replies") = Some(reply);
    }

    fn bodies(&self) -> Vec<Vec<u8>> {
        self.adapter.bodies.lock().expect("the bodies").clone()
    }

    fn batches(&self) -> Vec<(String, usize)> {
        self.sink.batches.lock().expect("the batches").clone()
    }

    fn assert_untouched(&self, case: &str) {
        assert_eq!(self.bodies(), Vec::<Vec<u8>>::new(), "{case}");
        assert_eq!(self.batches(), Vec::new(), "{case}");
    }

    async fn post(&self, channel: &str, headers: &Headers, body: impl Into<Body>) -> Result<Reply> {
        send(&self.router, post(channel, headers, body)?).await
    }
}

#[tokio::test]
async fn telegram_plaintext_configuration_never_becomes_active() -> Result<()> {
    use gobby_comms::polling::{DEFAULT_POLL_INTERVAL, PollingManager};
    use gobby_comms::runtime::{ActivationError, AdapterFactory, ChannelRuntime, RetryPolicy};
    use gobby_comms::telegram_adapter::{ChannelConfigWriter, TelegramAdapter};
    use gobby_core::postgres_pool::{Pool, PoolSettings};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

    struct Writer;

    impl ChannelConfigWriter for Writer {
        fn update(
            &self,
            _channel_id: Uuid,
            _values: Map<String, Value>,
        ) -> BoxFut<'_, Result<(), AdapterError>> {
            Box::pin(async { Ok(()) })
        }
    }

    struct TelegramFactory(Arc<TelegramAdapter>);

    impl AdapterFactory for TelegramFactory {
        fn adapter(&self, channel_type: &str) -> Option<Arc<dyn ChannelAdapter>> {
            (channel_type == "telegram").then(|| Arc::clone(&self.0) as Arc<dyn ChannelAdapter>)
        }

        fn webhook_base_url(&self) -> String {
            "https://hooks.test".into()
        }
    }

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let root = format!("http://{}", listener.local_addr()?);
    let server = tokio::spawn(async move {
        let body = r#"{"ok":true,"result":{"id":17,"username":"fixture_bot"}}"#;
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        for _ in 0..3 {
            let (socket, _) = listener.accept().await?;
            let mut socket = BufReader::new(socket);
            let mut line = String::new();
            let mut content_length = 0;
            loop {
                line.clear();
                if socket.read_line(&mut line).await? == 0 || line == "\r\n" {
                    break;
                }
                if let Some((name, value)) = line.split_once(':')
                    && name.eq_ignore_ascii_case("content-length")
                {
                    content_length = value.trim().parse()?;
                }
            }
            tokio::io::copy(
                &mut (&mut socket).take(content_length),
                &mut tokio::io::sink(),
            )
            .await?;
            socket.get_mut().write_all(response.as_bytes()).await?;
        }
        Ok::<_, anyhow::Error>(())
    });
    let adapter = Arc::new(TelegramAdapter::with_api_root(&root, Arc::new(Writer)));
    let sink = Arc::new(FakeSink::default());
    let policy = RetryPolicy::default();
    let runtime = Arc::new(ChannelRuntime::new(
        Arc::new(Pool::build(
            "postgresql://fixture@127.0.0.1:1/fixture",
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-telegram-activation-fixture".into(),
                acquire_timeout: Duration::from_secs(1),
            },
        )?),
        Arc::new(TelegramFactory(adapter)),
        Arc::new(Secrets),
        policy,
        Arc::new(PollingManager::new(
            sink.clone(),
            DEFAULT_POLL_INTERVAL,
            policy,
        )),
    ));
    let mut channel = ChannelConfig {
        id: Uuid::new_v4(),
        channel_type: "telegram".into(),
        name: "telegram-fixture".into(),
        enabled: true,
        config_json: Map::from_iter([("bot_token".into(), json!("17:fake"))]),
        webhook_secret: Some("fixture-setting".into()),
    };
    let activation = runtime.activate(&channel).await;
    assert!(
        !runtime.is_active(&channel.name),
        "an invalid webhook setting must not publish an active channel"
    );
    assert!(
        matches!(activation, Err(ActivationError::Adapter(AdapterError::Config(text)))
        if text == "Telegram webhook secret must be a secret-store reference")
    );

    let (_publisher, config) = config_channel(epoch(1, &[]));
    let ingress = Arc::new(WebhookIngress::new(
        runtime.clone(),
        sink.clone(),
        Arc::new(Secrets),
        Arc::new(Keys::default()),
        teams_time,
    ));
    let router = webhook_router(Some(ingress), config);
    let reply = send(&router, post(&channel.name, &Vec::new(), "{}")?).await?;
    assert_detail(
        &reply,
        StatusCode::BAD_REQUEST,
        "Channel 'telegram-fixture' not found or not active",
    );
    assert!(sink.batches.lock().expect("batches").is_empty());

    channel.webhook_secret = Some("$secret:tg_hook".into());
    let activation = runtime.activate(&channel).await;
    server.abort();
    match server.await {
        Ok(result) => result?,
        Err(error) if error.is_cancelled() => {}
        Err(error) => return Err(error.into()),
    }
    activation?;
    assert!(runtime.is_active(&channel.name));

    let body = json!({
        "update_id": 24,
        "message": {
            "message_id": 9,
            "from": {"id": 42, "first_name": "Fixture"},
            "chat": {"id": 42, "type": "private"},
            "text": "fixture hello"
        }
    });
    let reply = send(
        &router,
        post(&channel.name, &telegram_headers(), body.to_string())?,
    )
    .await?;
    assert_stored(&reply, 1);
    assert_eq!(*sink.batches.lock().expect("batches"), [(channel.name, 1)]);
    Ok(())
}

#[tokio::test]
async fn real_slack_adapter_flows_through_verified_ingress() -> Result<()> {
    let fixture: Value = serde_json::from_str(include_str!("fixtures/slack_inbound.json"))?;
    let challenge = fixture["challenge"]["payload"].to_string();
    let event = fixture["metadata_collision"]["payload"].to_string();
    let h = Harness::build_with_slack(&[], Keys::default(), slack_time, Some(SlackAdapter::new()));

    for body in [&challenge, &event] {
        assert_unverified(&h.post("slack", &vec![], body.clone()).await?, "slack");
    }
    assert!(h.batches().is_empty());

    let reply = h
        .post("slack", &slack_headers(&challenge), challenge)
        .await?;
    assert_eq!(reply.status, StatusCode::OK, "verified Slack challenge");
    assert_eq!(reply.content_type, "text/plain; charset=utf-8");
    assert_eq!(reply.text, "fixture-challenge");
    assert!(h.batches().is_empty());

    let reply = h.post("slack", &slack_headers(&event), event).await?;
    assert_stored(&reply, 1);
    let reply = h.post("slack", &slack_headers("{"), "{").await?;
    assert_detail(&reply, StatusCode::BAD_REQUEST, MALFORMED_PAYLOAD);
    assert_eq!(h.batches(), vec![("slack".to_owned(), 1)]);
    let selected = h
        .channels
        .active_channel("slack")
        .context("Slack channel")?;
    assert_eq!(
        h.sink.verified_channels.lock().unwrap().as_slice(),
        &[selected.config.id]
    );

    let rows = h.sink.received.lock().expect("received messages");
    let [row] = rows.as_slice() else {
        anyhow::bail!("expected one delivered Slack event")
    };
    assert_eq!(row.platform_destination, "C12345");
    assert_eq!(row.platform_thread_id.as_deref(), Some("thread.789"));
    assert_eq!(
        row.sender.as_ref().context("Slack actor")?.platform_user_id,
        "U12345"
    );
    assert_eq!(row.metadata["team_id"], "T_INSTALL");
    assert_eq!(row.metadata["api_app_id"], "A_INSTALL");
    assert!(row.attachments.is_empty());
    for key in [
        "files",
        "attachments",
        "callback_session_id",
        "callback_decision_id",
        "session_route",
        "platform_destination",
    ] {
        assert!(!row.metadata.contains_key(key), "unexpected key {key}");
    }
    let metadata = serde_json::to_string(&row.metadata)?;
    assert!(!metadata.contains("fixture-private"));
    assert!(!metadata.contains("fixture-nested-forged-session"));
    Ok(())
}

#[tokio::test]
async fn slack_requires_a_verified_installation_before_adapter_or_sink() -> Result<()> {
    let h = Harness::new(&[]);
    assert_stored(
        &h.post("slack", &slack_headers(SLACK_EVENT), SLACK_EVENT)
            .await?,
        1,
    );
    assert_eq!(h.batches(), vec![("slack".to_owned(), 1)]);

    for (claims, remove_config) in [
        (
            json!({"team_id": "other-team", "api_app_id": "A_INSTALL"}),
            false,
        ),
        (
            json!({"team_id": "T_INSTALL", "api_app_id": "other-app"}),
            false,
        ),
        (json!({"team_id": "T_INSTALL"}), false),
        (
            json!({"team_id": "T_INSTALL", "api_app_id": "A_INSTALL"}),
            true,
        ),
    ] {
        let h = Harness::new(&[]);
        if remove_config {
            h.channels
                .0
                .lock()
                .expect("active channels")
                .get_mut("slack")
                .expect("Slack channel")
                .config
                .config_json
                .remove("team_id");
        }
        let mut body = claims;
        body["type"] = json!("event_callback");
        let body = body.to_string();
        let reply = h.post("slack", &slack_headers(&body), body).await?;
        h.assert_untouched("a delivery without a matching Slack installation");
        assert_unverified(&reply, "slack");
    }

    let adapter = SlackAdapter::new();
    let h = Harness::build_with_slack(&[], Keys::default(), slack_time, Some(adapter));
    for mut body in [
        json!({}),
        json!({"team_id": "other-team", "api_app_id": "other-app"}),
    ] {
        body["type"] = json!("url_verification");
        body["challenge"] = json!("fixture-check");
        let body = body.to_string();
        let reply = h.post("slack", &slack_headers(&body), body).await?;
        assert_eq!(reply.status, StatusCode::OK);
        assert_eq!(reply.text, "fixture-check");
        assert!(h.batches().is_empty());
    }
    Ok(())
}

#[tokio::test]
async fn teams_refuses_a_shared_app_before_either_adapter_or_sink() -> Result<()> {
    let h = Harness::build(&[], Keys::default(), teams_time);
    let (headers, body) = teams_request()?;
    assert_stored(&h.post("teams", &headers, body.clone()).await?, 1);

    let h = Harness::build(&[], Keys::default(), teams_time);
    let mut second = h
        .channels
        .active_channel("teams")
        .context("first Teams channel")?;
    second.config.id = Uuid::new_v4();
    second.config.name = "other-teams".to_owned();
    h.channels
        .0
        .lock()
        .expect("active channels")
        .insert(second.config.name.clone(), second);
    for name in ["teams", "other-teams"] {
        let reply = h.post(name, &headers, body.clone()).await?;
        h.assert_untouched("a Teams app assigned to two active channels");
        assert_unverified(&reply, name);
    }
    Ok(())
}

#[tokio::test]
async fn teams_refuses_a_channel_changed_since_verification_began() -> Result<()> {
    for remove in [true, false] {
        let (open, gate) = mpsc::channel();
        let keys = Keys {
            gate: Some(Mutex::new(gate)),
            started: AtomicUsize::new(0),
        };
        let h = Harness::build(&[], keys, teams_time);
        let (headers, body) = teams_request()?;
        let request = post("teams", &headers, body)?;
        let router = h.router.clone();
        let pending = tokio::spawn(async move { send(&router, request).await });
        eventually("the Teams verifier holds the original app ID", async || {
            Ok(h.keys.started.load(Ordering::SeqCst) == 1)
        })
        .await?;
        {
            let mut channels = h.channels.0.lock().expect("active channels");
            if remove {
                channels.remove("teams");
            } else {
                channels
                    .get_mut("teams")
                    .context("Teams channel")?
                    .config
                    .config_json
                    .insert("app_id".to_owned(), json!("replacement-app"));
            }
        }
        drop(open);
        let reply = pending.await??;
        h.assert_untouched("a Teams channel changed after verification began");
        assert_unverified(&reply, "teams");
    }
    Ok(())
}

#[tokio::test]
async fn discord_requires_a_verified_application_before_adapter_or_sink() -> Result<()> {
    let h = Harness::new(&[]);
    assert_stored(
        &h.post("discord", &discord_headers(DISCORD_BODY), DISCORD_BODY)
            .await?,
        1,
    );
    for (body, remove_config) in [
        (r#"{"type":1,"application_id":"another-app"}"#, false),
        (r#"{"type":1}"#, false),
        (DISCORD_BODY, true),
    ] {
        let h = Harness::new(&[]);
        if remove_config {
            h.channels
                .0
                .lock()
                .expect("active channels")
                .get_mut("discord")
                .expect("Discord channel")
                .config
                .config_json
                .remove("application_id");
        }
        let reply = h.post("discord", &discord_headers(body), body).await?;
        h.assert_untouched("a Discord push without a matching application");
        assert_unverified(&reply, "discord");
    }
    Ok(())
}

fn epoch(revision: i64, settings: &[(&str, Value)]) -> ConfigEpoch {
    ConfigEpoch {
        revision,
        active_values: Arc::new(
            settings
                .iter()
                .map(|(key, value)| ((*key).to_owned(), value.clone()))
                .collect(),
        ),
    }
}

fn post(channel: &str, headers: &Headers, body: impl Into<Body>) -> Result<Request<Body>> {
    let mut request = Request::builder()
        .method(Method::POST)
        .uri(format!("/api/comms/webhooks/{channel}"));
    for (name, value) in headers {
        request = request.header(*name, value);
    }
    Ok(request.body(body.into())?)
}

async fn send(router: &Router, request: Request<Body>) -> Result<Reply> {
    let response = router.clone().as_service().call(request).await?;
    let status = response.status();
    let content_type = response
        .headers()
        .get("content-type")
        .map(|value| value.to_str().map(str::to_owned))
        .transpose()?
        .unwrap_or_default();
    let text = String::from_utf8(to_bytes(response.into_body(), usize::MAX).await?.to_vec())?;
    Ok(Reply {
        status,
        content_type,
        text,
    })
}

/// Waits, on the real clock, for work on another thread.
async fn eventually(what: &str, condition: impl AsyncFn() -> Result<bool>) -> Result<()> {
    for _ in 0..2_000 {
        if condition().await? {
            return Ok(());
        }
        tokio::task::yield_now().await;
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(condition().await?, "{what}");
    Ok(())
}

type Clock = fn() -> SystemTime;

/// A signed request for each platform, with the clock its signature is valid at.
fn signed() -> Result<Vec<(&'static str, Headers, String, Clock)>> {
    let slack = SLACK_EVENT.to_owned();
    let (teams_headers, teams_body) = teams_request()?;
    Ok(vec![
        ("slack", slack_headers(&slack), slack, slack_time),
        ("telegram", telegram_headers(), "{}".to_owned(), slack_time),
        (
            "discord",
            discord_headers(DISCORD_BODY),
            DISCORD_BODY.to_owned(),
            slack_time,
        ),
        (
            "sms",
            twilio_headers(TWILIO_URL),
            TWILIO_FORM.to_owned(),
            slack_time,
        ),
        ("teams", teams_headers, teams_body, teams_time),
    ])
}

#[tokio::test]
async fn each_platforms_signed_webhook_is_stored_and_acknowledged() -> Result<()> {
    for (channel, headers, body, clock) in signed()? {
        let h = Harness::build(&[], Keys::default(), clock);
        let reply = h.post(channel, &headers, body.clone()).await?;
        assert_stored(&reply, 1);
        assert_eq!(h.bodies(), vec![body.into_bytes()], "{channel}");
        assert_eq!(h.batches(), vec![(channel.to_owned(), 1)]);
        assert_eq!(h.adapter.acknowledged.load(Ordering::SeqCst), 1);
    }
    Ok(())
}

#[tokio::test]
async fn an_unsigned_or_altered_webhook_never_reaches_the_adapter() -> Result<()> {
    for (channel, headers, body, clock) in signed()? {
        let h = Harness::build(&[], Keys::default(), clock);
        assert_unverified(&h.post(channel, &vec![], body.clone()).await?, channel);
        let mut altered = headers.clone();
        for (_, value) in &mut altered {
            value.push('0');
        }
        assert_unverified(&h.post(channel, &altered, body.clone()).await?, channel);
        h.assert_untouched(channel);
    }
    Ok(())
}

#[tokio::test]
async fn an_altered_body_is_refused() -> Result<()> {
    for (channel, headers, body, clock) in signed()? {
        // Telegram's token does not cover the body.
        if channel == "telegram" {
            continue;
        }
        let altered = match channel {
            "sms" => format!("{body}&Extra=1"),
            "teams" => body.replace("amer", "emea"),
            _ => format!("{body} "),
        };
        assert_ne!(altered, body);
        let h = Harness::build(&[], Keys::default(), clock);
        assert_unverified(&h.post(channel, &headers, altered).await?, channel);
        h.assert_untouched(channel);
    }
    Ok(())
}

#[tokio::test]
async fn the_clock_bounds_a_replayed_signature() -> Result<()> {
    let body = "{}";
    let h = Harness::build(&[], Keys::default(), teams_time);
    let reply = h.post("slack", &slack_headers(body), body).await?;
    assert_unverified(&reply, "slack");
    h.assert_untouched("slack");
    Ok(())
}

#[tokio::test]
async fn a_type_without_a_webhook_signature_is_refused() -> Result<()> {
    let h = Harness::new(&[]);
    for channel in ["email", "gobby_chat", "unheard_of"] {
        let mut headers = telegram_headers();
        headers.extend(slack_headers("{}"));
        assert_unverified(&h.post(channel, &headers, "{}").await?, channel);
        h.assert_untouched(channel);
    }
    Ok(())
}

#[tokio::test]
async fn an_unknown_channel_and_a_missing_secret_answer_pythons_text() -> Result<()> {
    let h = Harness::new(&[]);
    assert_detail(
        &h.post("nowhere", &vec![], "{}").await?,
        StatusCode::BAD_REQUEST,
        "Channel 'nowhere' not found or not active",
    );
    assert_detail(
        &h.post("unresolved", &slack_headers("{}"), "{}").await?,
        StatusCode::BAD_REQUEST,
        "Webhook secret for channel 'unresolved' is not configured",
    );
    // Python quotes the name with `repr`.
    for (name, text) in [
        (
            "isn't",
            "Webhook secret for channel \"isn't\" is not configured",
        ),
        (
            "can't",
            "Webhook signature verification failed for channel \"can't\"",
        ),
    ] {
        let reply = h.post(name, &vec![], "{}").await?;
        assert_detail(&reply, StatusCode::BAD_REQUEST, text);
    }
    h.assert_untouched("refused");
    Ok(())
}

#[tokio::test]
async fn no_service_answers_503_to_a_post_only() -> Result<()> {
    let (_publisher, config) = config_channel(epoch(1, &[]));
    let router: Router = webhook_router(None, config);
    let reply = send(&router, post("slack", &vec![], "{}")?).await?;
    assert_detail(&reply, StatusCode::SERVICE_UNAVAILABLE, MANAGER_UNAVAILABLE);
    let request = Request::get("/api/comms/webhooks/slack").body(Body::empty())?;
    assert_eq!(send(&router, request).await?.text, "ok");
    Ok(())
}

#[tokio::test]
async fn twilio_verifies_only_against_the_configured_url() -> Result<()> {
    let attacker = "https://attacker.test/hook";
    let claimed = |url: &str| {
        let mut headers = twilio_headers(url);
        headers.push(("x-original-url", url.to_owned()));
        headers.push(("x-gobby-webhook-url", url.to_owned()));
        headers
    };
    let h = Harness::new(&[]);
    for channel in ["sms", "no-url"] {
        let reply = h.post(channel, &claimed(attacker), TWILIO_FORM).await?;
        assert_unverified(&reply, channel);
    }
    h.assert_untouched("a claimed URL");

    // Without its own URL a channel takes the daemon's public one.
    for base in ["https://hooks.test", "https://hooks.test/"] {
        let h = Harness::new(&[(BASE_URL_KEY, json!(base))]);
        let url = "https://hooks.test/api/comms/webhooks/no-url";
        let reply = h.post("no-url", &twilio_headers(url), TWILIO_FORM).await?;
        assert_stored(&reply, 1);
        let reply = h.post("no-url", &claimed(attacker), TWILIO_FORM).await?;
        assert_unverified(&reply, "no-url");
    }
    Ok(())
}

/// Without a webhook secret Slack's signing secret comes from the channel's configuration
/// (`slack.py`: `secret or self._signing_secret`), and without that one nothing verifies.
#[tokio::test]
async fn slack_falls_back_to_its_configured_signing_secret() -> Result<()> {
    let body = SLACK_EVENT;
    let h = Harness::new(&[]);
    for (channel, secret) in [
        ("slack-own", "another-secret"),
        ("slack-own", ""),
        ("slack-bare", SLACK_SECRET),
        ("slack-bare", ""),
    ] {
        let headers = slack_headers_signed_with(secret, body);
        assert_unverified(&h.post(channel, &headers, body).await?, channel);
    }
    h.assert_untouched("a wrong or missing secret");

    let reply = h.post("slack-own", &slack_headers(body), body).await?;
    assert_stored(&reply, 1);
    assert_eq!(h.batches(), vec![("slack-own".to_owned(), 1)]);
    Ok(())
}

#[tokio::test]
async fn a_signed_challenge_answers_its_text_unstored() -> Result<()> {
    let recorded: Value = serde_json::from_str(include_str!(
        "../../../tests/contracts/v3/comms_ext_webhook_url_verification.json"
    ))?;
    let body = recorded["request"]["body"].to_string();
    let challenge = recorded["response"]["body"].as_str().context("the text")?;
    let h = Harness::new(&[]);
    h.reply_with(Ok(vec![message("url_verification", challenge)]));

    assert_unverified(&h.post("slack", &vec![], body.clone()).await?, "slack");
    h.assert_untouched("an unsigned challenge");

    let reply = h.post("slack", &slack_headers(&body), body).await?;
    assert_eq!(
        (
            reply.status,
            reply.content_type.as_str(),
            reply.text.as_str()
        ),
        (StatusCode::OK, "text/plain; charset=utf-8", challenge)
    );
    assert_eq!(h.batches(), Vec::new());
    Ok(())
}

#[tokio::test]
async fn an_interaction_ping_answers_its_json_unstored() -> Result<()> {
    let recorded: Value = serde_json::from_str(include_str!(
        "../../../tests/contracts/v3/comms_ext_webhook_interaction_ping.json"
    ))?;
    let h = Harness::new(&[]);
    h.reply_with(Ok(vec![message("interaction_ping", r#"{"type": 1}"#)]));
    let reply = h
        .post("discord", &discord_headers(DISCORD_BODY), DISCORD_BODY)
        .await?;
    assert_eq!(
        (reply.status, reply.content_type.as_str(), reply.json()),
        (
            StatusCode::OK,
            "application/json",
            recorded["response"]["body"].clone()
        )
    );
    assert_eq!(h.batches(), Vec::new());
    Ok(())
}

#[tokio::test]
async fn a_recorded_bad_signature_gets_the_recorded_answer() -> Result<()> {
    let recorded: Value = serde_json::from_str(include_str!(
        "../../../tests/contracts/v3/comms_webhook_receive.json"
    ))?;
    let request = &recorded["request"];
    let sent = |name: &str| {
        request["headers"][name]
            .as_str()
            .map(str::to_owned)
            .context("a header")
    };
    let headers = vec![
        (
            "X-Slack-Request-Timestamp",
            sent("X-Slack-Request-Timestamp")?,
        ),
        ("X-Slack-Signature", sent("X-Slack-Signature")?),
    ];
    let h = Harness::new(&[]);
    let reply = h
        .post("slack", &headers, request["body"].to_string())
        .await?;
    let expected = recorded["response"]["body"]["detail"]
        .as_str()
        .context("the detail")?
        .replace("corpus-slack", "slack");
    assert_detail(&reply, StatusCode::BAD_REQUEST, &expected);
    h.assert_untouched("a bad signature");
    Ok(())
}

#[tokio::test]
async fn the_count_is_the_sinks() -> Result<()> {
    for count in [0, 1, 3] {
        let h = Harness::new(&[]);
        *h.sink.answers.lock().expect("the answers") = Some(count);
        let reply = h.post("telegram", &telegram_headers(), "{}").await?;
        assert_stored(&reply, count);
        assert_eq!(h.batches(), vec![("telegram".to_owned(), 1)]);
        assert_eq!(h.adapter.acknowledged.load(Ordering::SeqCst), count);
        // Nothing stored, nothing to acknowledge.
        assert_eq!(
            h.adapter.acknowledge_calls.load(Ordering::SeqCst),
            usize::from(count > 0)
        );
    }
    Ok(())
}

#[tokio::test]
async fn failures_answer_fixed_text() -> Result<()> {
    let internal = "Internal server error";
    let platform = || AdapterError::Platform(PRIVATE.to_owned());
    for error in [
        platform(),
        AdapterError::Transient(PRIVATE.to_owned()),
        AdapterError::Unsupported,
        // Also the adapter's own signature refusal: the route's check has passed by then.
        AdapterError::Config(PRIVATE.to_owned()),
    ] {
        let h = Harness::new(&[]);
        h.reply_with(Err(error));
        let reply = h.post("telegram", &telegram_headers(), "{}").await?;
        assert_detail(&reply, StatusCode::INTERNAL_SERVER_ERROR, internal);
        assert_eq!(h.batches(), Vec::new());
    }

    let h = Harness::new(&[]);
    h.sink.fails.store(true, Ordering::SeqCst);
    let reply = h.post("telegram", &telegram_headers(), "{}").await?;
    assert_detail(&reply, StatusCode::INTERNAL_SERVER_ERROR, internal);
    assert_eq!(h.adapter.acknowledged.load(Ordering::SeqCst), 0);

    let h = Harness::new(&[]);
    h.adapter.acknowledge_fails.store(true, Ordering::SeqCst);
    let reply = h.post("telegram", &telegram_headers(), "{}").await?;
    assert_detail(&reply, StatusCode::INTERNAL_SERVER_ERROR, internal);

    // Python's ValueErrors: a payload that cannot be read is not worth sending again.
    for malformed in [
        Err(AdapterError::Malformed),
        Ok(vec![message("interaction_ping", "not JSON")]),
    ] {
        let h = Harness::new(&[]);
        h.reply_with(malformed);
        let reply = h.post("telegram", &telegram_headers(), "{}").await?;
        assert_detail(&reply, StatusCode::BAD_REQUEST, MALFORMED_PAYLOAD);
        assert_eq!(h.batches(), Vec::new());
    }
    Ok(())
}

/// A body in two pieces that declares no length.
struct Pieces(Vec<Bytes>);

impl http_body::Body for Pieces {
    type Data = Bytes;
    type Error = std::io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> Poll<Option<Result<http_body::Frame<Bytes>, Self::Error>>> {
        Poll::Ready(self.0.pop().map(|piece| Ok(http_body::Frame::data(piece))))
    }
}

/// A body that sends one byte and then nothing, or fails.
struct Stalled {
    sent: bool,
    fails: bool,
}

impl http_body::Body for Stalled {
    type Data = Bytes;
    type Error = std::io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> Poll<Option<Result<http_body::Frame<Bytes>, Self::Error>>> {
        if !self.sent {
            self.sent = true;
            return Poll::Ready(Some(Ok(http_body::Frame::data(Bytes::from_static(b"{")))));
        }
        if self.fails {
            return Poll::Ready(Some(Err(std::io::Error::other(PRIVATE))));
        }
        Poll::Pending
    }
}

#[tokio::test]
async fn the_configured_body_cap_is_exact_and_live() -> Result<()> {
    let h = Harness::new(&[(MAX_BODY_KEY, json!(16))]);
    let headers = telegram_headers();
    assert_stored(&h.post("telegram", &headers, "x".repeat(16)).await?, 1);
    let halves = |last: usize| {
        Body::new(Pieces(vec![
            Bytes::from("x".repeat(last)),
            Bytes::from("x".repeat(8)),
        ]))
    };
    assert_stored(&h.post("telegram", &headers, halves(8)).await?, 1);
    let over = "body exceeds 16 bytes";
    let reply = h.post("telegram", &headers, "x".repeat(17)).await?;
    assert_detail(&reply, StatusCode::PAYLOAD_TOO_LARGE, over);
    let reply = h.post("telegram", &headers, halves(9)).await?;
    assert_detail(&reply, StatusCode::PAYLOAD_TOO_LARGE, over);
    assert_eq!(h.bodies().len(), 2);

    let raised = epoch(2, &[(MAX_BODY_KEY, json!(17))]);
    h.config
        .reload(|| async { Ok::<_, std::convert::Infallible>(raised) })
        .await?;
    assert_stored(&h.post("telegram", &headers, "x".repeat(17)).await?, 1);
    Ok(())
}

#[tokio::test]
async fn the_default_body_cap_is_one_mib() -> Result<()> {
    let h = Harness::new(&[]);
    let headers = telegram_headers();
    let mib = 1024 * 1024;
    assert_stored(&h.post("telegram", &headers, "x".repeat(mib)).await?, 1);
    let reply = h.post("telegram", &headers, "x".repeat(mib + 1)).await?;
    assert_detail(
        &reply,
        StatusCode::PAYLOAD_TOO_LARGE,
        "body exceeds 1048576 bytes",
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_stalled_body_is_given_up_at_the_configured_time() -> Result<()> {
    for (settings, seconds) in [(vec![], 10), (vec![(READ_TIMEOUT_KEY, json!(3))], 3)] {
        let h = Harness::new(&settings);
        let body = Body::new(Stalled {
            sent: false,
            fails: false,
        });
        let started = tokio::time::Instant::now();
        let reply = h.post("telegram", &telegram_headers(), body).await?;
        assert_detail(
            &reply,
            StatusCode::REQUEST_TIMEOUT,
            &format!("body not received within {seconds} seconds"),
        );
        assert_eq!(started.elapsed().as_secs(), seconds);
        h.assert_untouched("a stalled body");
    }
    Ok(())
}

#[tokio::test]
async fn a_failed_body_read_is_refused() -> Result<()> {
    let h = Harness::new(&[]);
    let body = Body::new(Stalled {
        sent: false,
        fails: true,
    });
    let reply = h.post("telegram", &telegram_headers(), body).await?;
    assert_detail(
        &reply,
        StatusCode::BAD_REQUEST,
        "There was an error parsing the body",
    );
    h.assert_untouched("a failed read");
    Ok(())
}

/// The one check is taken by a key fetch that blocks its thread. Another webhook is refused at
/// once, also after the first request has timed out, because its check still runs.
#[tokio::test(start_paused = true)]
async fn running_signature_checks_are_bounded_until_they_end() -> Result<()> {
    let (open, gate) = mpsc::channel();
    let keys = Keys {
        gate: Some(Mutex::new(gate)),
        started: AtomicUsize::new(0),
    };
    let h = Harness::build(&[(MAX_VERIFICATIONS_KEY, json!(1))], keys, teams_time);
    let (headers, body) = teams_request()?;
    let request = post("teams", &headers, body.clone())?;
    let router = h.router.clone();
    let waiting = tokio::spawn(async move { send(&router, request).await });
    eventually("the key fetch starts", async || {
        Ok(h.keys.started.load(Ordering::SeqCst) == 1)
    })
    .await?;

    let busy = h.post("telegram", &telegram_headers(), "{}").await?;
    assert_detail(&busy, StatusCode::SERVICE_UNAVAILABLE, VERIFICATIONS_BUSY);
    tokio::time::advance(Duration::from_secs(6)).await;
    assert_unverified(&waiting.await??, "teams");
    let busy = h.post("telegram", &telegram_headers(), "{}").await?;
    assert_eq!(busy.status, StatusCode::SERVICE_UNAVAILABLE);
    h.assert_untouched("a full house");

    drop(open);
    eventually("the ended check gives up its place", async || {
        let reply = h.post("telegram", &telegram_headers(), "{}").await?;
        let accepted = reply.status == StatusCode::OK;
        assert!(accepted || reply.status == StatusCode::SERVICE_UNAVAILABLE);
        Ok(accepted)
    })
    .await
}

#[tokio::test]
async fn a_platform_that_hangs_up_cannot_interrupt_storing() -> Result<()> {
    let h = Harness::new(&[]);
    let gate = Arc::new(Notify::new());
    *h.sink.gate.lock().expect("the gate") = Some(Arc::clone(&gate));
    let request = post("telegram", &telegram_headers(), "{}")?;
    let router = h.router.clone();
    let platform = tokio::spawn(async move { send(&router, request).await });
    eventually("the sink takes the message", async || {
        Ok(h.batches().len() == 1)
    })
    .await?;
    platform.abort();
    assert!(platform.await.is_err_and(|error| error.is_cancelled()));
    assert_eq!(h.adapter.acknowledged.load(Ordering::SeqCst), 0);

    gate.notify_one();
    eventually("the stored message is acknowledged", async || {
        Ok(h.adapter.acknowledged.load(Ordering::SeqCst) == 1)
    })
    .await
}

#[tokio::test]
async fn a_head_is_a_get_without_its_body() -> Result<()> {
    let h = Harness::new(&[]);
    let request = Request::head("/api/comms/webhooks/slack?challenge=c1").body(Body::empty())?;
    let reply = send(&h.router, request).await?;
    assert_eq!((reply.status, reply.text.as_str()), (StatusCode::OK, ""));
    h.assert_untouched("HEAD");
    Ok(())
}

#[tokio::test]
async fn a_get_echoes_its_challenge_as_python_does() -> Result<()> {
    let recorded: Value = serde_json::from_str(include_str!(
        "../../../tests/contracts/v3/comms_webhook_verify.json"
    ))?;
    let token = recorded["request"]["query"]["validationToken"]
        .as_str()
        .context("the token")?;
    let recorded_query = format!("?validationToken={token}");
    let h = Harness::new(&[]);
    for (query, expected) in [
        (
            recorded_query.as_str(),
            recorded["response"]["body"].as_str().context("the body")?,
        ),
        ("?challenge=c1", "c1"),
        ("?challenge=c1&validationToken=v1", "v1"),
        ("?validationToken=&challenge=c1", "c1"),
        ("?validationToken=v1&validationToken=v2", "v2"),
        ("?challenge=a%20b+c%3Cd%3E", "a b c<d>"),
        ("?challenge=", "ok"),
        ("", "ok"),
    ] {
        let uri = format!("/api/comms/webhooks/nowhere{query}");
        let reply = send(&h.router, Request::get(uri).body(Body::empty())?).await?;
        assert_eq!(
            (
                reply.status,
                reply.content_type.as_str(),
                reply.text.as_str()
            ),
            (StatusCode::OK, "text/plain; charset=utf-8", expected),
            "{query}"
        );
    }
    h.assert_untouched("a GET");
    Ok(())
}
