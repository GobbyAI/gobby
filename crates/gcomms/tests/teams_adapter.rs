use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use anyhow::{Context as _, Result};
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use gobby_comms::adapter::{
    AdapterCall, AdapterError, ChannelAdapter, InboundDelivery, InboundMessage, OutboundMessage,
    SecretLookup,
};
use gobby_comms::model::ChannelConfig;
use gobby_comms::polling::{InboundSink, SinkError};
use gobby_comms::runtime::{ActiveChannel, ActiveChannels};
use gobby_comms::teams::TeamsAdapter;
use gobby_comms::teams_webhook::TeamsKeySource;
use gobby_comms::webhook_ingress::{WebhookIngress, webhook_router};
use gobby_core::family::{ConfigEpoch, ConfigEpochPublisher, config_channel};
use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value, json};
use tower_service::Service as _;
use uuid::Uuid;

#[path = "common/fake_http.rs"]
mod fake_http;

use fake_http::{FakeHttp, Reply};

const APP_ID: &str = "11111111-2222-3333-4444-555555555555";
const SECRET: &str = "fixture-app-password";
const TOKEN: &str = "fixture-token";
const SERVICE: &str = "https://smba.trafficmanager.net/amer/";
const DESTINATION: &str = "19:fixture@thread.tacv2";
const TOKEN_PATH: &str = "/botframework.com/oauth2/v2.0/token";
const ACTIVITY_PATH: &str = "/amer/v3/conversations/19%3Afixture%40thread.tacv2/activities";

fn fixture() -> Value {
    serde_json::from_str(include_str!("fixtures/teams_adapter.json")).expect("Python capture")
}

fn verifier_fixture() -> Value {
    serde_json::from_str(include_str!("fixtures/teams_webhook.json")).expect("verifier fixture")
}

fn unusable_service_fixture() -> Value {
    // This JWT was signed offline for this test. The fixture contains only its public key.
    serde_json::from_str(include_str!("fixtures/teams_unusable_service.json"))
        .expect("signed unusable service fixture")
}

fn signed_header() -> Result<String> {
    let fixtures = verifier_fixture();
    let case = fixtures["cases"]
        .as_array()
        .and_then(|cases| cases.iter().find(|case| case["name"] == "valid"))
        .context("valid verifier fixture")?;
    let field = |name: &str| case[name].as_str().context("text verifier fixture field");
    Ok(format!(
        "{}{}.{}.{}",
        field("scheme")?,
        URL_SAFE_NO_PAD.encode(field("header")?),
        URL_SAFE_NO_PAD.encode(field("claims")?),
        field("signature")?,
    ))
}

fn fixture_time() -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(1_766_000_000)
}

struct Secrets;

impl SecretLookup for Secrets {
    fn resolve(&self, name: &str) -> Option<String> {
        Some(
            match name {
                "fixture-app" => APP_ID,
                "fixture-password" => SECRET,
                "other-app" => "other-app-id",
                _ => return None,
            }
            .to_owned(),
        )
    }
}

struct Keys(Value);

impl TeamsKeySource for Keys {
    fn fetch(&self) -> AdapterCall<'_, Value> {
        Box::pin(async { Ok(self.0.clone()) })
    }
}

struct Channel(ActiveChannel);

impl ActiveChannels for Channel {
    fn active_channel(&self, name: &str) -> Option<ActiveChannel> {
        (name == self.0.config.name).then(|| self.0.clone())
    }

    fn active_channels(&self) -> Vec<ActiveChannel> {
        vec![self.0.clone()]
    }
}

#[derive(Default)]
struct Sink(Mutex<Vec<InboundMessage>>);

impl InboundSink for Sink {
    fn handle_verified_inbound<'a>(
        &'a self,
        name: &'a str,
        _channel_id: Uuid,
        messages: Vec<InboundMessage>,
    ) -> BoxFut<'a, Result<Vec<InboundMessage>, SinkError>> {
        self.handle_inbound(name, messages)
    }

    fn handle_inbound<'a>(
        &'a self,
        _name: &'a str,
        messages: Vec<InboundMessage>,
    ) -> BoxFut<'a, Result<Vec<InboundMessage>, SinkError>> {
        Box::pin(async move {
            self.0
                .lock()
                .expect("sink rows")
                .extend(messages.iter().cloned());
            Ok(messages)
        })
    }

    fn idle<'a>(&'a self, _name: &'a str) -> BoxFut<'a, Result<(), SinkError>> {
        Box::pin(async { Ok(()) })
    }
}

struct Ingress {
    router: Router,
    sink: Arc<Sink>,
    _config: Arc<ConfigEpochPublisher>,
}

impl Ingress {
    fn new(config: ChannelConfig, adapter: Arc<TeamsAdapter>) -> Self {
        let sink = Arc::new(Sink::default());
        let channels = Arc::new(Channel(ActiveChannel { config, adapter }));
        let (publisher, settings) = config_channel(ConfigEpoch {
            revision: 1,
            active_values: Arc::default(),
        });
        let mut keys = verifier_fixture()["key_set"].clone();
        keys["keys"]
            .as_array_mut()
            .expect("key set array")
            .push(unusable_service_fixture()["key"].clone());
        let ingress = WebhookIngress::new(
            channels,
            Arc::clone(&sink) as Arc<dyn InboundSink>,
            Arc::new(Secrets),
            Arc::new(Keys(keys)),
            fixture_time,
        );
        Self {
            router: webhook_router(Some(Arc::new(ingress)), settings),
            sink,
            _config: publisher,
        }
    }

    async fn post(
        &self,
        authorization: Option<&str>,
        body: impl Into<Body>,
    ) -> Result<(StatusCode, Value)> {
        let mut request = Request::post("/api/comms/webhooks/teams");
        if let Some(authorization) = authorization {
            request = request.header("authorization", authorization);
        }
        let response = self
            .router
            .clone()
            .as_service()
            .call(request.body(body.into())?)
            .await?;
        let status = response.status();
        let body = to_bytes(response.into_body(), 4096).await?;
        Ok((status, serde_json::from_slice(&body)?))
    }

    async fn deliver(&self, authorization: &str, activity: &Value) -> Result<i64> {
        let (status, body) = self.post(Some(authorization), activity.to_string()).await?;
        assert_eq!(status, StatusCode::OK);
        body["messages"]
            .as_i64()
            .context("message count from ingress")
    }
}

fn config(id: u128) -> ChannelConfig {
    ChannelConfig {
        id: Uuid::from_u128(id),
        channel_type: "teams".to_owned(),
        name: "teams".to_owned(),
        enabled: true,
        config_json: Map::from_iter([
            ("app_id".to_owned(), json!("$secret:fixture-app")),
            ("app_password".to_owned(), json!("fixture-password")),
        ]),
        webhook_secret: None,
    }
}

fn socket(fake: &FakeHttp) -> Result<SocketAddr> {
    Ok(fake.root().trim_start_matches("http://").parse()?)
}

fn adapter(auth: &FakeHttp, connector: &FakeHttp) -> Result<Arc<TeamsAdapter>> {
    Ok(Arc::new(TeamsAdapter::for_loopback(
        socket(auth)?,
        socket(connector)?,
        SERVICE,
    )?))
}

fn outbound(destination: &str, text: &str) -> OutboundMessage {
    OutboundMessage {
        platform_destination: destination.to_owned(),
        content: text.to_owned(),
        content_type: "text".to_owned(),
        platform_thread_id: None,
        id: None,
        session_id: None,
        metadata: Map::new(),
    }
}

fn token() -> Reply {
    Reply::json(&json!({"access_token": TOKEN}))
}

fn sent(id: &str) -> Reply {
    Reply::json(&json!({"id": id}))
}

fn assert_safe(error: &AdapterError) {
    for value in [
        SECRET,
        TOKEN,
        "private-provider-body",
        "unresolved-password",
    ] {
        assert!(!format!("{error} {error:?}").contains(value));
    }
}

#[tokio::test]
async fn connects_with_bot_framework_form() -> Result<()> {
    let auth = FakeHttp::serve(vec![token()]);
    let connector = FakeHttp::serve(vec![sent("unexpected")]);
    let adapter = adapter(&auth, &connector)?;
    adapter.connect(&config(1), &Secrets).await?;
    assert!(adapter.supports_webhooks());
    assert!(!adapter.supports_polling());
    assert!(adapter.inbound(InboundDelivery::Poll).await?.is_empty());
    let requests = auth.finish();
    let [request] = requests.as_slice() else {
        anyhow::bail!("expected one eager OAuth request")
    };
    assert_eq!(
        (request.method.as_str(), request.path.as_str()),
        ("POST", TOKEN_PATH)
    );
    assert!(request.header("authorization").is_none());
    assert_eq!(
        request.header("content-type"),
        Some("application/x-www-form-urlencoded")
    );
    let uri = reqwest::Url::parse(&format!(
        "https://fixture.test/?{}",
        std::str::from_utf8(&request.body)?
    ))?;
    let form = Value::Object(
        uri.query_pairs()
            .map(|(key, value)| (key.into_owned(), json!(value)))
            .collect(),
    );
    assert_eq!(form, fixture()["requests"][0]["form"]);
    adapter.disconnect().await?;
    assert!(connector.finish().is_empty());
    Ok(())
}

#[tokio::test]
async fn refuses_bad_credentials_and_token_responses() -> Result<()> {
    let auth = FakeHttp::serve(vec![
        token(),
        Reply::Answer(401, vec![], "private-provider-body".into()),
        Reply::json(&json!({"access_token":"invalid\r\nheader"})),
        Reply::json(&json!({"access_token":TOKEN,"expires_in":"private-provider-body"})),
    ]);
    let connector = FakeHttp::serve(vec![sent("unexpected")]);
    let adapter = adapter(&auth, &connector)?;
    let mut invalid = config(1);
    invalid.config_json["app_password"] = json!("unresolved-password");
    assert_safe(
        &adapter
            .connect(&invalid, &Secrets)
            .await
            .expect_err("unresolved reference"),
    );
    adapter.connect(&config(1), &Secrets).await?;
    let ingress = Ingress::new(config(1), Arc::clone(&adapter));
    assert_eq!(
        ingress
            .deliver(&signed_header()?, &fixture()["input"])
            .await?,
        1
    );
    for _ in 0..3 {
        assert_safe(
            &adapter
                .connect(&config(1), &Secrets)
                .await
                .expect_err("bad OAuth answer"),
        );
        assert_safe(
            &adapter
                .outbound(&outbound(DESTINATION, "no stale credentials"))
                .await
                .expect_err("disconnected"),
        );
    }
    assert_eq!(auth.finish().len(), 4);
    assert!(connector.finish().is_empty());
    Ok(())
}

async fn advance(seconds: u64) {
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(seconds)).await;
    tokio::time::resume();
}

#[tokio::test]
async fn refreshes_once_for_concurrent_sends() -> Result<()> {
    let auth = FakeHttp::serve(vec![
        token(),
        Reply::json(&json!({"access_token":"fixture-token-two","expires_in":900})),
        Reply::Answer(401, vec![], "private-provider-body".into()),
    ]);
    let connector = FakeHttp::serve(vec![
        sent("fresh"),
        sent("shared"),
        sent("shared"),
        sent("unexpected-after-refresh-refusal"),
    ]);
    let adapter = adapter(&auth, &connector)?;
    adapter.connect(&config(1), &Secrets).await?;
    let ingress = Ingress::new(config(1), Arc::clone(&adapter));
    assert_eq!(
        ingress
            .deliver(&signed_header()?, &fixture()["input"])
            .await?,
        1
    );
    let message = outbound(DESTINATION, "message");
    let refresh_after = fixture()["default_refresh_after"]
        .as_u64()
        .context("default refresh seconds")?;
    advance(refresh_after - 5).await;
    assert_eq!(adapter.outbound(&message).await?.as_deref(), Some("fresh"));
    advance(5).await;
    let (left, right) = tokio::join!(adapter.outbound(&message), adapter.outbound(&message));
    assert_eq!(left?.as_deref(), Some("shared"));
    assert_eq!(right?.as_deref(), Some("shared"));
    advance(
        fixture()["explicit_refresh_after"]
            .as_u64()
            .context("explicit refresh seconds")?,
    )
    .await;
    assert_safe(
        &adapter
            .outbound(&message)
            .await
            .expect_err("refresh refused"),
    );
    assert_eq!(auth.finish().len(), 3);
    let wires = connector.finish();
    assert_eq!(wires.len(), 3);
    assert_eq!(
        wires[0].header("authorization"),
        Some("Bearer fixture-token")
    );
    for wire in &wires[1..] {
        assert_eq!(
            wire.header("authorization"),
            Some("Bearer fixture-token-two")
        );
    }
    Ok(())
}

#[tokio::test]
async fn a_teams_chat_reply_requires_its_originating_verified_route_after_reload() -> Result<()> {
    let auth = FakeHttp::serve(vec![token(), token()]);
    let connector = FakeHttp::serve(vec![sent("same-route"), sent("unexpected")]);
    let adapter = adapter(&auth, &connector)?;
    let channel = config(1);
    adapter.connect(&channel, &Secrets).await?;
    let ingress = Ingress::new(channel.clone(), Arc::clone(&adapter));
    let header = signed_header()?;
    let activity = fixture()["input"].clone();
    assert_eq!(ingress.deliver(&header, &activity).await?, 1);

    let mut reply = outbound(DESTINATION, "Reply after reload");
    reply.platform_thread_id = Some("root-17".into());
    reply
        .metadata
        .insert("teams_reply_service_url".into(), json!(SERVICE));
    adapter.disconnect().await?;
    adapter.connect(&channel, &Secrets).await?;
    assert_safe(
        &adapter
            .outbound(&reply)
            .await
            .expect_err("route lost on reload"),
    );
    assert_eq!(ingress.deliver(&header, &activity).await?, 1);
    assert_eq!(
        adapter.outbound(&reply).await?.as_deref(),
        Some("same-route")
    );

    reply.metadata.insert(
        "teams_reply_service_url".into(),
        json!("https://smba.trafficmanager.net/emea/"),
    );
    assert_safe(&adapter.outbound(&reply).await.expect_err("route changed"));
    reply
        .metadata
        .insert("teams_reply_service_url".into(), Value::Null);
    assert_safe(
        &adapter
            .outbound(&reply)
            .await
            .expect_err("no originating route"),
    );

    assert_eq!(auth.finish().len(), 2);
    let wires = connector.finish();
    assert_eq!(wires.len(), 1);
    assert_eq!(wires[0].path, ACTIVITY_PATH);
    let body: Value = serde_json::from_slice(&wires[0].body)?;
    assert_eq!(body["replyToId"], "root-17");
    Ok(())
}

#[tokio::test]
async fn sends_text_cards_and_proactive_activities() -> Result<()> {
    let auth = FakeHttp::serve(vec![token()]);
    let redirect = FakeHttp::serve(vec![sent("redirected")]);
    let connector = FakeHttp::serve(vec![
        sent("sent-fixture"),
        sent("sent-fixture"),
        Reply::json(&json!({})),
        Reply::Answer(302, vec![("location", redirect.root())], String::new()),
    ]);
    let adapter = adapter(&auth, &connector)?;
    adapter.connect(&config(1), &Secrets).await?;
    let ingress = Ingress::new(config(1), Arc::clone(&adapter));
    let fixture = fixture();
    assert_eq!(
        ingress
            .deliver(&signed_header()?, &fixture["input"])
            .await?,
        1
    );

    let mut text = outbound(DESTINATION, "Thread reply");
    text.platform_thread_id = Some("root-17".into());
    let mut card = outbound(DESTINATION, &fixture["card"].to_string());
    card.content_type = "adaptive_card".to_owned();
    let proactive = outbound(DESTINATION, "Proactive hello");
    let mut bad_card = card.clone();
    bad_card.content = "[]".to_owned();
    assert_safe(
        &adapter
            .outbound(&bad_card)
            .await
            .expect_err("card must be an object"),
    );
    assert_eq!(
        adapter.outbound(&text).await?.as_deref(),
        fixture["send_ids"][0].as_str()
    );
    assert_eq!(
        adapter.outbound(&card).await?.as_deref(),
        fixture["send_ids"][1].as_str()
    );
    assert_eq!(adapter.outbound(&proactive).await?, None);
    assert_safe(&adapter.outbound(&text).await.expect_err("redirect refused"));

    assert_eq!(auth.finish().len(), 1);
    let wires = connector.finish();
    assert_eq!(wires.len(), 4);
    for (wire, oracle) in wires.iter().zip([1, 2, 4, 1]) {
        assert_eq!(
            (wire.method.as_str(), wire.path.as_str()),
            ("POST", ACTIVITY_PATH)
        );
        assert_eq!(wire.header("authorization"), Some("Bearer fixture-token"));
        assert_eq!(
            serde_json::from_slice::<Value>(&wire.body)?,
            fixture["requests"][oracle]["activity"]
        );
    }
    assert!(redirect.finish().is_empty());
    Ok(())
}

#[tokio::test]
async fn refuses_unsafe_service_roots_and_segments() -> Result<()> {
    let auth = FakeHttp::serve(vec![token()]);
    let connector = FakeHttp::serve(vec![sent("prior-route"), sent("unexpected")]);
    for root in [
        "http://fixture.test/amer/",
        "https://@fixture.test/",
        "https://fixture.test/amer/?key=value",
        "https://fixture.test/amer/#fragment",
        "https://fixture.test:9443/amer/",
        "https://127.0.0.1/amer/",
        "https://fixture.test/amer/%2e%2e/",
        "https://fixture.test/amer\\other/",
    ] {
        assert!(
            TeamsAdapter::for_loopback(socket(&auth)?, socket(&connector)?, root).is_err(),
            "unsafe root {root}"
        );
    }
    let adapter = adapter(&auth, &connector)?;
    adapter.connect(&config(1), &Secrets).await?;
    let mut bare_ref = config(1);
    bare_ref.config_json["app_id"] = json!("fixture-app");
    let ingress = Ingress::new(bare_ref, Arc::clone(&adapter));
    let header = signed_header()?;
    let mut activity = fixture()["input"].clone();
    assert_eq!(ingress.deliver(&header, &activity).await?, 1);
    let message = outbound(DESTINATION, "previously verified route");
    assert_eq!(
        adapter.outbound(&message).await?.as_deref(),
        Some("prior-route")
    );
    for id in [".", "..", "a/b", "a%2fb", "a%5Cb", "a\nb"] {
        activity["conversation"]["id"] = json!(id);
        assert_eq!(ingress.deliver(&header, &activity).await?, 1);
        assert_eq!(
            ingress
                .sink
                .0
                .lock()
                .expect("sink rows")
                .last()
                .context("normalized unsafe route ID")?
                .platform_destination,
            id,
        );
        assert_safe(
            &adapter
                .outbound(&outbound(id, "no outbound"))
                .await
                .expect_err("unsafe route"),
        );
    }
    let unusable = unusable_service_fixture();
    activity["conversation"]["id"] = json!(DESTINATION);
    activity["serviceUrl"] = unusable["serviceUrl"].clone();
    let header = format!(
        "Bearer {}.{}.{}",
        unusable["header"]
            .as_str()
            .context("synthetic JWT header")?,
        unusable["claims"]
            .as_str()
            .context("synthetic JWT claims")?,
        unusable["signature"]
            .as_str()
            .context("synthetic JWT signature")?,
    );
    assert_eq!(ingress.deliver(&header, &activity).await?, 1);
    {
        let rows = ingress.sink.0.lock().expect("sink rows");
        let normalized = rows
            .last()
            .context("normalized Activity with unusable service URL")?;
        assert_eq!(normalized.platform_destination, DESTINATION);
        assert!(!normalized.metadata.contains_key("service_url"));
        assert_eq!(
            normalized.metadata["conversation_reference"].get("service_url"),
            Some(&Value::Null),
        );
    }
    assert_safe(
        &adapter
            .outbound(&message)
            .await
            .expect_err("unusable root clears the prior route"),
    );
    let wires = connector.finish();
    let [wire] = wires.as_slice() else {
        anyhow::bail!("only the send before unusable Activity should reach the connector")
    };
    assert_eq!(wire.path, ACTIVITY_PATH);
    assert_eq!(auth.finish().len(), 1);
    Ok(())
}

#[tokio::test]
async fn normalizes_verified_activity_for_the_sink() -> Result<()> {
    let auth = FakeHttp::serve(vec![token()]);
    let connector = FakeHttp::serve(vec![sent("unexpected")]);
    let adapter = adapter(&auth, &connector)?;
    adapter.connect(&config(1), &Secrets).await?;
    let ingress = Ingress::new(config(1), adapter);
    let header = signed_header()?;
    let fixture = fixture();
    let mut activity = fixture["input"].clone();
    activity["callback_session_id"] = json!("forged-session");
    activity["token"] = json!("private-provider-body");
    assert_eq!(ingress.deliver(&header, &activity).await?, 1);
    let rows = ingress.sink.0.lock().expect("sink rows").clone();
    let [row] = rows.as_slice() else {
        anyhow::bail!("one normalized Teams Activity")
    };
    let sender = row.sender.as_ref().context("typed sender")?;
    assert_eq!(row.platform_destination, DESTINATION);
    assert!(row.attachments.is_empty());
    assert_eq!(
        json!({
            "content": row.content, "content_type": row.content_type,
            "identity_id": sender.platform_user_id, "platform_message_id": row.platform_message_id,
            "platform_thread_id": row.platform_thread_id, "metadata": row.metadata,
        }),
        fixture["normalized"]
    );
    assert_eq!(
        sender.display_name.as_deref(),
        fixture["normalized"]["metadata"]["external_username"].as_str()
    );
    activity["from"]
        .as_object_mut()
        .context("from object")?
        .remove("name");
    assert_eq!(ingress.deliver(&header, &activity).await?, 1);
    assert_eq!(
        ingress.sink.0.lock().expect("sink rows")[1].metadata["external_username"],
        "user-fixture"
    );
    activity["type"] = json!("typing");
    assert_eq!(ingress.deliver(&header, &activity).await?, 0);
    assert!(!ingress.post(Some(&header), "{").await?.0.is_success());
    assert_eq!(ingress.sink.0.lock().expect("sink rows").len(), 2);
    assert_eq!(auth.finish().len(), 1);
    assert!(connector.finish().is_empty());
    Ok(())
}

#[tokio::test]
async fn only_bound_activity_can_establish_a_route() -> Result<()> {
    let auth = FakeHttp::serve(vec![token(), token(), token()]);
    let connector = FakeHttp::serve(vec![
        sent("capacity"),
        sent("relearned"),
        sent("unexpected-after-disconnect"),
    ]);
    let adapter = adapter(&auth, &connector)?;
    let header = signed_header()?;
    let mut activity = fixture()["input"].clone();
    let mut message = outbound(DESTINATION, "send via verified route");
    message
        .metadata
        .insert("service_url".into(), json!("https://untrusted.test/"));
    message.metadata.insert(
        "conversation_reference".into(),
        json!({"service_url":"https://untrusted.test/"}),
    );

    let ingress = Ingress::new(config(1), Arc::clone(&adapter));
    let mut wrong_audience = config(1);
    wrong_audience.config_json["app_id"] = json!("$secret:other-app");
    adapter.connect(&wrong_audience, &Secrets).await?;
    assert!(
        !ingress
            .post(Some(&header), activity.to_string())
            .await?
            .0
            .is_success()
    );
    assert!(ingress.sink.0.lock().expect("sink rows").is_empty());
    assert_safe(
        &adapter
            .outbound(&message)
            .await
            .expect_err("wrong audience must not seed a route on the same connection"),
    );
    adapter.connect(&config(1), &Secrets).await?;
    let mut literal_app = config(1);
    literal_app.config_json["app_id"] = json!(APP_ID);
    let missing_lookup = Ingress::new(literal_app, Arc::clone(&adapter));
    let (status, body) = missing_lookup
        .post(Some(&header), activity.to_string())
        .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        body["detail"],
        "Webhook signature verification failed for channel 'teams'"
    );
    assert!(missing_lookup.sink.0.lock().expect("sink rows").is_empty());
    assert_safe(
        &adapter
            .outbound(&message)
            .await
            .expect_err("unresolved app ID cannot seed a route"),
    );
    let wrong_adapter = Ingress::new(config(2), Arc::clone(&adapter));
    assert!(
        !wrong_adapter
            .post(Some(&header), activity.to_string())
            .await?
            .0
            .is_success()
    );
    assert!(wrong_adapter.sink.0.lock().expect("sink rows").is_empty());
    assert!(
        !ingress
            .post(None, activity.to_string())
            .await?
            .0
            .is_success()
    );
    activity["serviceUrl"] = json!("https://smba.trafficmanager.net/emea/");
    assert!(
        !ingress
            .post(Some(&header), activity.to_string())
            .await?
            .0
            .is_success()
    );
    activity["serviceUrl"] = json!(SERVICE);
    assert!(
        adapter
            .inbound(InboundDelivery::Pushed {
                payload: activity.to_string().as_bytes(),
                headers: &[]
            })
            .await
            .is_err()
    );
    assert!(ingress.sink.0.lock().expect("sink rows").is_empty());
    assert_safe(
        &adapter
            .outbound(&message)
            .await
            .expect_err("no verified route"),
    );
    assert_eq!(ingress.deliver(&header, &activity).await?, 1);
    for index in 1..1024 {
        activity["conversation"]["id"] = json!(format!("conversation-{index}"));
        assert_eq!(ingress.deliver(&header, &activity).await?, 1);
    }
    assert_eq!(
        adapter.outbound(&message).await?.as_deref(),
        Some("capacity")
    );
    activity["conversation"]["id"] = json!("conversation-1024");
    assert_eq!(ingress.deliver(&header, &activity).await?, 1);
    assert_safe(&adapter.outbound(&message).await.expect_err("evicted route"));
    activity["conversation"]["id"] = json!(DESTINATION);
    assert_eq!(ingress.deliver(&header, &activity).await?, 1);
    assert_eq!(
        adapter.outbound(&message).await?.as_deref(),
        Some("relearned")
    );
    adapter.disconnect().await?;
    assert!(
        !ingress
            .post(Some(&header), activity.to_string())
            .await?
            .0
            .is_success()
    );
    assert_safe(
        &adapter
            .outbound(&message)
            .await
            .expect_err("disconnected route"),
    );
    assert_eq!(auth.finish().len(), 2);
    let wires = connector.finish();
    assert_eq!(wires.len(), 2);
    assert!(wires.iter().all(|wire| wire.path == ACTIVITY_PATH));
    Ok(())
}
