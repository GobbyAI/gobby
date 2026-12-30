//! A6.1 and A6.2: Teams bounded checks, store credentials and app reservation.
//!
//! Bot Framework tokens come from gcomms' recorded Teams fixtures, signed offline: only their
//! public keys are in the repository. The signature covers the token, not the payload, and the
//! payload is tied to it only by `serviceUrl`, so each row writes its own activity around a
//! recorded token. Requests reach the composed router in memory.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, ensure};
use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::Request;
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Json, Response};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use gobby_comms::adapter::{AdapterCall, AdapterError, OutboundMessage};
use gobby_comms::channels::CommsChannels;
use gobby_comms::model::ChannelConfig;
use gobby_comms::runtime::ActiveChannels;
use gobby_comms::teams_webhook::TeamsKeySource;
use gobby_comms::webhook_ingress::VERIFICATIONS_BUSY;
use gobby_daemon::comms_activation::channel_owner::{NativeChannelParts, NativeChannels};
use gobby_daemon::comms_activation::providers::{LiveTeamsKeys, LoopbackEndpoints, TeamsLoopback};
use serde_json::{Map, Value, json};
use tokio::sync::{Notify, Semaphore, watch};
use tokio::time::timeout;
use tower_service::Service;

use super::fixtures::{Recorder, Rig, RigOptions, WAIT, channel, set_clock};

/// The verified service root of both recorded tokens.
const SERVICE_ROOT: &str = "https://smba.trafficmanager.net/amer/";
/// The fixed key path of `TEAMS_KEYS_URL`, served by the loopback key server.
const KEYS_PATH: &str = "/v1/.well-known/keys";
/// The OAuth path below the token origin (`teams.rs` `TOKEN_PATH`).
const OAUTH_PATH: &str = "/botframework.com/oauth2/v2.0/token";
/// `communications.webhook_max_verifications`' contract default.
const MAX_VERIFICATIONS: usize = 16;
/// `communications.webhook_max_body_bytes`' contract default.
const MAX_BODY: usize = 1_048_576;
/// Both recorded tokens expire at this second.
const TOKEN_EXPIRY: u64 = 1_766_003_300;
const CONVERSATION: &str = "19:fixture-conversation";
const APP_SECRET: &str = "TEAMS_FIXTURE_APP";
const PASSWORD_SECRET: &str = "TEAMS_FIXTURE_PASSWORD";

fn verifier_fixture() -> Value {
    serde_json::from_str(include_str!(
        "../../../gcomms/tests/fixtures/teams_webhook.json"
    ))
    .expect("the recorded Teams verifier fixture")
}

fn unusable_fixture() -> Value {
    serde_json::from_str(include_str!(
        "../../../gcomms/tests/fixtures/teams_unusable_service.json"
    ))
    .expect("the recorded unusable-service Teams fixture")
}

fn text(value: &Value, field: &str) -> String {
    value[field]
        .as_str()
        .expect("a fixture text field")
        .to_owned()
}

/// The bot both recorded tokens are issued for.
fn app_id() -> String {
    text(&verifier_fixture(), "app_id")
}

/// The time both recorded tokens are valid at.
fn fixture_now() -> SystemTime {
    let seconds = verifier_fixture()["now"]
        .as_u64()
        .expect("the fixture time");
    UNIX_EPOCH + Duration::from_secs(seconds)
}

/// The recorded valid token for [`SERVICE_ROOT`].
fn valid_token() -> String {
    verifier_token("valid")
}

fn verifier_token(name: &str) -> String {
    let fixture = verifier_fixture();
    let case = fixture["cases"]
        .as_array()
        .and_then(|cases| cases.iter().find(|case| case["name"] == name))
        .expect("the named verifier fixture case");
    format!(
        "{}{}.{}.{}",
        text(case, "scheme"),
        URL_SAFE_NO_PAD.encode(text(case, "header")),
        URL_SAFE_NO_PAD.encode(text(case, "claims")),
        text(case, "signature"),
    )
}

/// The recorded token whose `serviceUrl` carries userinfo, so it is no usable route.
fn unusable_token() -> (String, String) {
    let fixture = unusable_fixture();
    let token = format!(
        "Bearer {}.{}.{}",
        text(&fixture, "header"),
        text(&fixture, "claims"),
        text(&fixture, "signature"),
    );
    (token, text(&fixture, "serviceUrl"))
}

/// Both fixtures' public keys in one set.
fn key_set() -> Value {
    let mut keys = verifier_fixture()["key_set"]["keys"]
        .as_array()
        .expect("the fixture keys")
        .clone();
    keys.push(unusable_fixture()["key"].clone());
    json!({ "keys": keys })
}

fn activity(id: &str, service: &str) -> Vec<u8> {
    activity_for(id, service, CONVERSATION)
}

fn activity_for(id: &str, service: &str, conversation: &str) -> Vec<u8> {
    serde_json::to_vec(&json!({
        "type": "message",
        "id": id,
        "text": format!("fixture text {id}"),
        "serviceUrl": service,
        "from": {"id": "fixture-user", "name": "Fixture User"},
        "conversation": {"id": conversation},
        "recipient": {"id": "fixture-bot"},
    }))
    .expect("an activity is JSON")
}

fn reply() -> OutboundMessage {
    OutboundMessage {
        platform_destination: CONVERSATION.into(),
        content: "fixture reply".into(),
        content_type: "text".into(),
        platform_thread_id: None,
        id: None,
        session_id: None,
        metadata: Map::new(),
    }
}

/// One request a loopback fake received.
#[derive(Clone)]
struct Hit {
    method: Method,
    path: String,
    authorization: Option<String>,
}

type Reply = Arc<dyn Fn(&Hit) -> Response + Send + Sync>;

/// A loopback HTTP fake: it records every request and holds each answer while shut.
#[derive(Clone)]
struct Fake {
    hits: Arc<Mutex<Vec<Hit>>>,
    arrived: Arc<Notify>,
    open: Arc<watch::Sender<bool>>,
}

impl Fake {
    async fn start(
        reply: impl Fn(&Hit) -> Response + Send + Sync + 'static,
    ) -> Result<(Self, SocketAddr)> {
        let fake = Self {
            hits: Arc::default(),
            arrived: Arc::new(Notify::new()),
            open: Arc::new(watch::channel(true).0),
        };
        let reply: Reply = Arc::new(reply);
        let state = fake.clone();
        let router = Router::new().fallback(move |request: Request| {
            let (state, reply) = (state.clone(), Arc::clone(&reply));
            async move {
                let hit = Hit {
                    method: request.method().clone(),
                    path: request.uri().path().to_owned(),
                    authorization: request
                        .headers()
                        .get(header::AUTHORIZATION)
                        .and_then(|value| value.to_str().ok())
                        .map(str::to_owned),
                };
                let _ = axum::body::to_bytes(request.into_body(), usize::MAX).await;
                state.hits.lock().unwrap().push(hit.clone());
                state.arrived.notify_waiters();
                let mut open = state.open.subscribe();
                let _ = open.wait_for(|open| *open).await;
                reply(&hit)
            }
        });
        let address = Rig::serve(router).await?;
        Ok((fake, address))
    }

    fn hold(&self) {
        self.open.send_replace(false);
    }

    fn release(&self) {
        self.open.send_replace(true);
    }

    fn count(&self, method: &Method, path: &str) -> usize {
        self.hits
            .lock()
            .unwrap()
            .iter()
            .filter(|hit| hit.method == method && hit.path == path)
            .count()
    }

    fn hits(&self) -> Vec<Hit> {
        self.hits.lock().unwrap().clone()
    }

    async fn wait_for(&self, method: &Method, path: &str, count: usize) -> Result<()> {
        timeout(WAIT, async {
            loop {
                let arrived = self.arrived.notified();
                if self.count(method, path) >= count {
                    return;
                }
                arrived.await;
            }
        })
        .await
        .with_context(|| format!("{count} {method} {path} within the bound"))
    }
}

fn json_reply(status: StatusCode, body: Value) -> Response {
    (status, Json(body)).into_response()
}

/// The Teams provider fakes and a rig composed over them.
struct Teams {
    rig: Rig,
    oauth: Fake,
    connector: Fake,
    endpoints: LoopbackEndpoints,
}

impl Teams {
    async fn compose() -> Result<Self> {
        Self::compose_with_connector(|_| json_reply(StatusCode::OK, json!({"id": "fixture-reply"})))
            .await
    }

    async fn compose_with_connector(
        reply: impl Fn(&Hit) -> Response + Send + Sync + 'static,
    ) -> Result<Self> {
        let (oauth, oauth_address) = Fake::start(|_| {
            json_reply(
                StatusCode::OK,
                json!({
                    "token_type": "Bearer",
                    "expires_in": 3600,
                    "access_token": "fixture-access-token",
                }),
            )
        })
        .await?;
        let (connector, connector_address) = Fake::start(reply).await?;
        let endpoints = LoopbackEndpoints {
            teams: Some(TeamsLoopback {
                oauth: oauth_address,
                connector: connector_address,
                service_root: SERVICE_ROOT.into(),
            }),
            ..LoopbackEndpoints::default()
        };
        let rig = Rig::compose(RigOptions {
            endpoints: endpoints.clone(),
            ..RigOptions::default()
        })?;
        rig.seed_secret(APP_SECRET, &app_id()).await?;
        rig.seed_secret(PASSWORD_SECRET, "fixture-app-password")
            .await?;
        set_clock(fixture_now());
        Ok(Self {
            rig,
            oauth,
            connector,
            endpoints,
        })
    }

    async fn channel(&self, name: &str, app: &str, password: &str) -> Result<ChannelConfig> {
        let channel = channel(
            name,
            "teams",
            json!({"app_id": app, "app_password": password}),
        );
        self.rig.seed_channel(&channel).await?;
        Ok(channel)
    }

    fn token_requests(&self) -> usize {
        self.oauth.count(&Method::POST, OAUTH_PATH)
    }

    /// Activity sends the connector received with the fake OAuth token.
    fn sends(&self) -> usize {
        self.connector
            .hits()
            .iter()
            .filter(|hit| {
                hit.method == Method::POST
                    && hit.path.starts_with("/amer/v3/conversations/")
                    && hit.path.ends_with("/activities")
                    && hit.authorization.as_deref() == Some("Bearer fixture-access-token")
            })
            .count()
    }

    async fn egress(&self, name: &str) -> Result<Option<String>, AdapterError> {
        let active = self
            .rig
            .activation
            .runtime()
            .active_channel(name)
            .ok_or_else(|| AdapterError::Config("fixture channel is not active".into()))?;
        active.adapter.outbound(&reply()).await
    }

    /// A router whose key source is the production one over a loopback key server.
    fn router_over(&self, keys: SocketAddr) -> Result<Router> {
        let source = LiveTeamsKeys::for_loopback(keys)
            .map_err(|error| anyhow::anyhow!("loopback key source: {error}"))?;
        Ok(self.rig.router_with_keys(Arc::new(source)))
    }
}

type Answer = (StatusCode, Value);

#[tokio::test]
async fn teams_429_reaches_only_its_channel_limiter() -> Result<()> {
    use super::rate_limits::{assert_hold, replies};

    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let peer_calls = Arc::clone(&calls);
    let teams = Teams::compose_with_connector(move |_| {
        replies(&peer_calls, json!({"id": "fixture-reply"}), false)
    })
    .await?;
    teams
        .rig
        .seed_secret("RATE_LIMIT_TEAMS_OTHER_APP", "x")
        .await?;
    let password = format!("$secret:{PASSWORD_SECRET}");
    let limited = teams
        .channel("limited", &format!("$secret:{APP_SECRET}"), &password)
        .await?;
    let unaffected = teams
        .channel(
            "unaffected",
            "$secret:RATE_LIMIT_TEAMS_OTHER_APP",
            &password,
        )
        .await?;
    let (_keys, keys_address) = Fake::start(|_| json_reply(StatusCode::OK, key_set())).await?;
    let router = teams.router_over(keys_address)?;
    let token = verifier_token("audience in a list");
    let runtime = teams.rig.activation.runtime();
    for row in [&limited, &unaffected] {
        runtime
            .activate(row)
            .await
            .expect("fixture Teams channel activates");
        let answer = post(
            &router,
            &row.name,
            Some(&token),
            Body::from(activity(&row.name, SERVICE_ROOT)),
        )
        .await?;
        assert!(
            stored_one(&answer),
            "verified Teams activity installed its route"
        );
    }
    assert_hold(
        &teams.rig,
        &calls,
        &limited.name,
        &unaffected.name,
        CONVERSATION,
    )
    .await
}

async fn post(router: &Router, name: &str, token: Option<&str>, body: Body) -> Result<Answer> {
    let mut request = axum::http::Request::post(format!("/api/comms/webhooks/{name}")).header(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    if let Some(token) = token {
        request = request.header(header::AUTHORIZATION, token);
    }
    let response = router.clone().call(request.body(body)?).await?;
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await?;
    Ok((
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    ))
}

async fn post_activity(router: &Router, name: &str, id: &str) -> Result<Answer> {
    let body = Body::from(activity(id, SERVICE_ROOT));
    post(router, name, Some(&valid_token()), body).await
}

fn refused(answer: &Answer) -> bool {
    answer.0 == StatusCode::BAD_REQUEST
        && answer.1["detail"]
            .as_str()
            .is_some_and(|detail| detail.starts_with("Webhook signature verification failed"))
}

fn not_active(answer: &Answer) -> bool {
    answer.0 == StatusCode::BAD_REQUEST
        && answer.1["detail"]
            .as_str()
            .is_some_and(|detail| detail.ends_with("not found or not active"))
}

fn stored_one(answer: &Answer) -> bool {
    answer.0 == StatusCode::OK && answer.1 == json!({"status": "ok", "messages": 1})
}

async fn verified_route_fixture(teams: &Teams) -> Result<ChannelConfig> {
    let app = format!("$secret:{APP_SECRET}");
    let password = format!("$secret:{PASSWORD_SECRET}");
    let fixture = teams
        .channel("teams-route-persistence", &app, &password)
        .await?;
    let stored = gobby_comms::store::channel_by_name(&teams.rig.pool, &fixture.name)
        .await?
        .context("product reader must load the seeded Teams channel")?;
    assert_eq!(stored, fixture);
    teams.rig.activation.runtime().activate(&stored).await?;
    Ok(stored)
}

#[tokio::test]
async fn teams_verified_route_delivers_after_reopening_the_owner() -> Result<()> {
    let teams = Teams::compose().await?;
    let channel = verified_route_fixture(&teams).await?;
    let (_keys, keys_address) = Fake::start(|_| json_reply(StatusCode::OK, key_set())).await?;
    let router = teams.router_over(keys_address)?;
    let answer = post_activity(&router, &channel.name, "establish-route").await?;
    assert!(stored_one(&answer), "verified inbound: {answer:?}");
    assert_eq!(teams.sends(), 0);

    drop(router);
    teams.rig.activation.runtime().stop().await;
    let reopened = teams.rig.reopen_activation(teams.endpoints.clone())?;
    let runtime = reopened.runtime();
    runtime.activate(&channel).await?;
    let adapter = runtime
        .active_channel(&channel.name)
        .context("reopened Teams channel is active")?
        .adapter;
    let delivered = adapter.outbound(&reply()).await;
    runtime.stop().await;
    delivered.context("authenticated Teams route must survive reopening the owner")?;
    assert_eq!(teams.sends(), 1);
    Ok(())
}

#[tokio::test]
async fn teams_verified_route_delivers_after_cache_eviction() -> Result<()> {
    let teams = Teams::compose().await?;
    let channel = verified_route_fixture(&teams).await?;
    let (_keys, keys_address) = Fake::start(|_| json_reply(StatusCode::OK, key_set())).await?;
    let router = teams.router_over(keys_address)?;
    let answer = post_activity(&router, &channel.name, "establish-route").await?;
    assert!(stored_one(&answer), "verified inbound: {answer:?}");

    let token = valid_token();
    for index in 0..1_024 {
        let destination = format!("19:fixture-other-{index}");
        let body = Body::from(activity_for(&destination, SERVICE_ROOT, &destination));
        let answer = post(&router, &channel.name, Some(&token), body).await?;
        assert!(
            stored_one(&answer),
            "verified conversation {index}: {answer:?}"
        );
    }
    assert_eq!(teams.sends(), 0);
    let delivered = teams.egress(&channel.name).await;
    teams.rig.activation.runtime().stop().await;
    delivered.context("authenticated Teams route must survive cache eviction")?;
    assert_eq!(teams.sends(), 1);
    Ok(())
}

#[tokio::test]
async fn teams_route_invalidation_survives_reopening_and_requires_fresh_proof() -> Result<()> {
    let teams = Teams::compose().await?;
    let channel = verified_route_fixture(&teams).await?;
    let (_keys, keys_address) = Fake::start(|_| json_reply(StatusCode::OK, key_set())).await?;
    let router = teams.router_over(keys_address)?;
    let answer = post_activity(&router, &channel.name, "establish-route").await?;
    assert!(stored_one(&answer), "verified inbound: {answer:?}");
    teams.egress(&channel.name).await?;

    let (token, service) = unusable_token();
    let mut activity: Value = serde_json::from_slice(&activity("invalidate-route", &service))?;
    activity["from"]["id"] = json!("a-different-fixture-user");
    let answer = post(
        &router,
        &channel.name,
        Some(&token),
        Body::from(serde_json::to_vec(&activity)?),
    )
    .await?;
    assert!(stored_one(&answer), "verified invalidation: {answer:?}");
    assert!(teams.egress(&channel.name).await.is_err());

    drop(router);
    teams.rig.activation.runtime().stop().await;
    let reopened = teams.rig.reopen_activation(teams.endpoints.clone())?;
    let runtime = reopened.runtime();
    runtime.activate(&channel).await?;
    let adapter = runtime
        .active_channel(&channel.name)
        .context("reopened Teams channel is active")?
        .adapter;
    let mut captured_reply = reply();
    captured_reply.metadata.insert(
        gobby_comms::teams::TEAMS_REPLY_SERVICE_URL.into(),
        json!(SERVICE_ROOT),
    );
    assert!(adapter.outbound(&reply()).await.is_err());
    assert!(adapter.outbound(&captured_reply).await.is_err());
    assert_eq!(teams.sends(), 1);
    runtime.stop().await;
    Ok(())
}

#[tokio::test]
async fn teams_route_is_refused_after_credential_rotation_without_fresh_proof() -> Result<()> {
    let teams = Teams::compose().await?;
    let channel = verified_route_fixture(&teams).await?;
    let (_keys, keys_address) = Fake::start(|_| json_reply(StatusCode::OK, key_set())).await?;
    let router = teams.router_over(keys_address)?;
    let answer = post_activity(&router, &channel.name, "establish-route").await?;
    assert!(stored_one(&answer), "verified inbound: {answer:?}");
    teams.egress(&channel.name).await?;
    drop(router);
    teams.rig.activation.runtime().stop().await;

    // Rotating back to the old bytes is still a credential change.
    teams
        .rig
        .seed_secret(PASSWORD_SECRET, "fixture-app-password-rotated")
        .await?;
    teams
        .rig
        .seed_secret(PASSWORD_SECRET, "fixture-app-password")
        .await?;
    let reopened = teams.rig.reopen_activation(teams.endpoints.clone())?;
    let runtime = reopened.runtime();
    runtime.activate(&channel).await?;
    let adapter = runtime
        .active_channel(&channel.name)
        .context("reopened Teams channel is active")?
        .adapter;
    assert!(adapter.outbound(&reply()).await.is_err());
    assert_eq!(teams.sends(), 1);
    runtime.stop().await;
    Ok(())
}

#[tokio::test]
async fn teams_route_survives_renaming_but_not_reverting_a_credential_reference() -> Result<()> {
    let teams = Teams::compose().await?;
    let channel = verified_route_fixture(&teams).await?;
    let runtime = teams.rig.activation.runtime();
    let owner = NativeChannels::new(NativeChannelParts {
        pool: teams.rig.pool.clone(),
        machine_id: teams.rig.machine_id,
        secrets: teams.rig.secrets.clone(),
        runtime: runtime.clone(),
    });
    let (_keys, keys_address) = Fake::start(|_| json_reply(StatusCode::OK, key_set())).await?;
    let router = teams.router_over(keys_address)?;
    let answer = post_activity(&router, &channel.name, "establish-route").await?;
    assert!(stored_one(&answer), "verified inbound: {answer:?}");

    let renamed = "teams-renamed-route-persistence";
    owner
        .update(
            channel.id,
            serde_json::from_value(json!({ "name": renamed }))?,
        )
        .await
        .expect("rename through the native channel owner");
    teams.egress(renamed).await?;
    assert_eq!(teams.sends(), 1, "rename preserves the verified route");

    let other_password = "TEAMS_FIXTURE_OTHER_PASSWORD";
    teams
        .rig
        .seed_secret(other_password, "other-fixture-password")
        .await?;
    for reference in [other_password, PASSWORD_SECRET] {
        owner
            .update(
                channel.id,
                serde_json::from_value(json!({
                    "config": { "app_password": format!("$secret:{reference}") },
                }))?,
            )
            .await
            .expect("update the Teams credential reference");
        assert!(matches!(
            teams.egress(renamed).await,
            Err(AdapterError::Config(reason)) if reason == "Teams conversation has no verified route"
        ));
    }
    assert_eq!(teams.sends(), 1, "old proof cannot be revived");

    let answer = post_activity(&router, renamed, "refresh-route").await?;
    assert!(stored_one(&answer), "fresh verified inbound: {answer:?}");
    teams.egress(renamed).await?;
    assert_eq!(teams.sends(), 2);
    runtime.stop().await;
    Ok(())
}

/// A key source whose fetch waits for the test, counting starts.
struct HeldKeys {
    entered: Notify,
    release: Semaphore,
    fetches: AtomicUsize,
}

impl HeldKeys {
    fn held() -> Arc<Self> {
        Arc::new(Self {
            entered: Notify::new(),
            release: Semaphore::new(0),
            fetches: AtomicUsize::new(0),
        })
    }
}

impl TeamsKeySource for HeldKeys {
    fn fetch(&self) -> AdapterCall<'_, Value> {
        Box::pin(async move {
            self.fetches.fetch_add(1, Ordering::SeqCst);
            self.entered.notify_one();
            let permit = self
                .release
                .acquire()
                .await
                .map_err(|_| AdapterError::Transient("fixture key source closed".into()))?;
            drop(permit);
            Ok(key_set())
        })
    }
}

/// How a loopback key server fails a fetch.
#[derive(Clone, Copy, Debug)]
enum KeyFailure {
    Timeout,
    ServerError,
    Malformed,
    Empty,
}

fn failing_reply(failure: KeyFailure) -> Response {
    match failure {
        KeyFailure::ServerError => json_reply(StatusCode::INTERNAL_SERVER_ERROR, json!({})),
        KeyFailure::Malformed => (StatusCode::OK, "not a key set").into_response(),
        KeyFailure::Empty => json_reply(StatusCode::OK, json!({"keys": []})),
        // Held by the fake, so the source's own deadline ends it.
        KeyFailure::Timeout => json_reply(StatusCode::OK, key_set()),
    }
}

#[tokio::test]
async fn teams_checks_are_bounded_and_activity_owns_its_route() -> Result<()> {
    let teams = Teams::compose().await?;
    let runtime = teams.rig.activation.runtime();
    let name = "teams-bounded";
    let app = format!("$secret:{APP_SECRET}");
    let password = format!("$secret:{PASSWORD_SECRET}");
    let ch = teams.channel(name, &app, &password).await?;

    let activated = runtime.activate(&ch).await;
    assert!(activated.is_ok(), "Teams activation: {activated:?}");
    assert_eq!(
        teams.token_requests(),
        1,
        "the fake OAuth is hit once at activation"
    );

    let (keys, keys_address) = Fake::start(|_| json_reply(StatusCode::OK, key_set())).await?;
    let router = teams.router_over(keys_address)?;

    // Over the body limit: 413 before any verification.
    let large = Body::from(vec![b'a'; MAX_BODY + 1]);
    let answer = post(&router, name, Some(&valid_token()), large).await?;
    assert_eq!(answer.0, StatusCode::PAYLOAD_TOO_LARGE, "{answer:?}");

    // A body that never finishes: 408 at the read timeout, under paused time with no I/O.
    tokio::time::pause();
    let slow = Body::from_stream(futures_util::stream::pending::<Result<Bytes, std::io::Error>>());
    let answer = post(&router, name, Some(&valid_token()), slow).await?;
    tokio::time::resume();
    assert_eq!(answer.0, StatusCode::REQUEST_TIMEOUT, "{answer:?}");
    assert_eq!(
        keys.count(&Method::GET, KEYS_PATH),
        0,
        "no key fetch for an unread body"
    );

    // A valid activity is stored once under the verified channel and routes its own reply.
    let answer = post_activity(&router, name, "activity-1").await?;
    assert!(stored_one(&answer), "valid activity: {answer:?}");
    let stored = teams.rig.stored(ch.id).await?;
    assert_eq!(stored.len(), 1, "stored once");
    assert_eq!(stored[0]["channel_id"], json!(ch.id));
    assert_eq!(stored[0]["platform_message_id"], json!("activity-1"));
    let sent = teams.egress(name).await;
    assert!(
        matches!(&sent, Ok(Some(id)) if id == "fixture-reply"),
        "reply: {sent:?}"
    );
    assert_eq!(
        teams.sends(),
        1,
        "the reply went to the activity's own service root"
    );

    // N queued requests share one GET on the fixed path.
    let (queued, queued_address) = Fake::start(|_| json_reply(StatusCode::OK, key_set())).await?;
    queued.hold();
    let router = teams.router_over(queued_address)?;
    let mut requests = Vec::new();
    for index in 0..4 {
        let router = router.clone();
        requests.push(tokio::spawn(async move {
            post_activity(&router, name, &format!("queued-{index}")).await
        }));
    }
    queued.wait_for(&Method::GET, KEYS_PATH, 1).await?;
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
    queued.release();
    for request in requests {
        let answer = timeout(WAIT, request).await???;
        assert!(stored_one(&answer), "queued request delivered: {answer:?}");
    }
    assert_eq!(
        queued.count(&Method::GET, KEYS_PATH),
        1,
        "one GET for N queued requests"
    );
    assert_eq!(queued.hits().len(), 1, "nothing but the fixed path");

    // A redirect is not followed.
    let (redirect, redirect_address) = Fake::start(|hit| {
        if hit.path == KEYS_PATH {
            (StatusCode::FOUND, [(header::LOCATION, "/elsewhere")]).into_response()
        } else {
            json_reply(StatusCode::OK, key_set())
        }
    })
    .await?;
    let router = teams.router_over(redirect_address)?;
    let answer = post_activity(&router, name, "redirected").await?;
    assert!(refused(&answer), "redirected key set: {answer:?}");
    assert_eq!(redirect.count(&Method::GET, KEYS_PATH), 1);
    assert_eq!(
        redirect.count(&Method::GET, "/elsewhere"),
        0,
        "a 302 is not followed"
    );

    // A failed start refuses safely and allows no second GET inside the window.
    for failure in [
        KeyFailure::Timeout,
        KeyFailure::ServerError,
        KeyFailure::Malformed,
        KeyFailure::Empty,
    ] {
        let (failing, failing_address) = Fake::start(move |_| failing_reply(failure)).await?;
        if matches!(failure, KeyFailure::Timeout) {
            failing.hold();
        }
        let router = teams.router_over(failing_address)?;
        for attempt in 0..2 {
            let id = format!("{failure:?}-{attempt}");
            let answer = timeout(WAIT, post_activity(&router, name, &id)).await??;
            assert!(
                refused(&answer),
                "{failure:?} attempt {attempt}: {answer:?}"
            );
        }
        assert_eq!(
            failing.count(&Method::GET, KEYS_PATH),
            1,
            "{failure:?}: no second GET inside the window"
        );
    }

    // `max_verifications + 1` concurrent checks: the last is refused busy.
    let held = HeldKeys::held();
    let router = teams.rig.router_with_keys(held.clone());
    let entered = held.entered.notified();
    let mut checks = Vec::new();
    for index in 0..MAX_VERIFICATIONS {
        let router = router.clone();
        checks.push(tokio::spawn(async move {
            post_activity(&router, name, &format!("busy-{index}")).await
        }));
    }
    timeout(WAIT, entered).await.context("the held key fetch")?;
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
    let answer = post_activity(&router, name, "busy-over").await?;
    assert_eq!(answer.0, StatusCode::SERVICE_UNAVAILABLE, "{answer:?}");
    assert_eq!(answer.1["detail"], json!(VERIFICATIONS_BUSY));
    held.release.add_permits(MAX_VERIFICATIONS);
    for check in checks {
        timeout(WAIT, check).await???;
    }

    let stored = teams.rig.stored(ch.id).await?;
    let ids: Vec<&str> = stored
        .iter()
        .filter_map(|row| row["platform_message_id"].as_str())
        .collect();
    ensure!(
        ids.iter().filter(|id| **id == "activity-1").count() == 1,
        "the first activity stays stored once"
    );
    ensure!(
        !ids.contains(&"busy-over"),
        "the busy request stored nothing"
    );
    Ok(())
}

#[tokio::test]
async fn teams_token_expiring_while_the_key_fetch_is_held_is_refused() -> Result<()> {
    let teams = Teams::compose().await?;
    let runtime = teams.rig.activation.runtime();
    let name = "teams-expiry";
    let app = format!("$secret:{APP_SECRET}");
    let password = format!("$secret:{PASSWORD_SECRET}");
    let ch = teams.channel(name, &app, &password).await?;

    let activated = runtime.activate(&ch).await;
    assert!(activated.is_ok(), "Teams activation: {activated:?}");
    assert_eq!(
        teams.token_requests(),
        1,
        "activation finished before the paused segment"
    );

    // The token is valid when verification starts: it expires 2 s after the clock.
    set_clock(UNIX_EPOCH + Duration::from_secs(TOKEN_EXPIRY - 2));
    // The same ingress composition over an in-memory sink (amendment 11): a regression that
    // accepted the expired token never reaches hub I/O under paused time.
    let held = HeldKeys::held();
    let recorder = Arc::new(Recorder::default());
    let router = teams.rig.router_with_sink(held.clone(), recorder.clone());

    tokio::time::pause();
    let entered = held.entered.notified();
    tokio::pin!(entered);
    let mut request = {
        let router = router.clone();
        tokio::spawn(async move { post_activity(&router, name, "expiring").await })
    };
    tokio::select! {
        biased;
        () = &mut entered => {}
        early = &mut request => {
            tokio::time::resume();
            anyhow::bail!("the request returned before the key fetch was entered: {early:?}");
        }
    }
    // Past the token's expiry, below the 4 s source, 5 s key and verification deadlines.
    tokio::time::advance(Duration::from_secs(3)).await;
    held.release.add_permits(1);
    let answer = request.await??;
    tokio::time::resume();

    assert!(
        refused(&answer),
        "expired during the held fetch: {answer:?}"
    );
    assert_eq!(held.fetches.load(Ordering::SeqCst), 1);
    assert_eq!(
        recorder.calls.load(Ordering::SeqCst),
        0,
        "the sink saw no call"
    );
    Ok(())
}

#[tokio::test]
async fn teams_secret_lookup_and_invalid_root_clear_egress() -> Result<()> {
    let teams = Teams::compose().await?;
    let runtime = teams.rig.activation.runtime();
    let app = format!("$secret:{APP_SECRET}");
    let password = format!("$secret:{PASSWORD_SECRET}");
    let primary = teams.channel("teams-primary", &app, &password).await?;

    let activated = runtime.activate(&primary).await;
    assert!(activated.is_ok(), "Teams activation: {activated:?}");
    assert_eq!(teams.token_requests(), 1);

    let (_keys, keys_address) = Fake::start(|_| json_reply(StatusCode::OK, key_set())).await?;
    let router = teams.router_over(keys_address)?;

    // An unseeded name stays inactive, and verification refuses its requests.
    let unseeded = teams
        .channel(
            "teams-unseeded",
            "$secret:TEAMS_FIXTURE_UNSEEDED",
            &password,
        )
        .await?;
    assert!(
        runtime.activate(&unseeded).await.is_err(),
        "unseeded app ID"
    );
    assert!(!runtime.is_active("teams-unseeded"));
    let answer = post_activity(&router, "teams-unseeded", "unseeded").await?;
    assert!(not_active(&answer), "unseeded channel: {answer:?}");

    // A bare password is refused before connect.
    let bare = teams
        .channel("teams-bare", &app, "fixture-plain-password")
        .await?;
    assert!(runtime.activate(&bare).await.is_err(), "bare app_password");
    assert!(!runtime.is_active("teams-bare"));
    assert_eq!(
        teams.token_requests(),
        1,
        "neither refused channel reached OAuth"
    );

    // Two channels with one app ID, activated concurrently: exactly one publishes.
    runtime.deactivate("teams-primary", Some(&primary)).await;
    let left = teams.channel("teams-left", &app, &password).await?;
    let right = teams.channel("teams-right", &app, &password).await?;
    let (left_result, right_result) =
        tokio::join!(runtime.activate(&left), runtime.activate(&right));
    assert_eq!(
        usize::from(left_result.is_ok()) + usize::from(right_result.is_ok()),
        1,
        "exactly one of two channels with one app ID publishes: {left_result:?} {right_result:?}"
    );
    let (winner, loser) = if left_result.is_ok() {
        (&left, &right)
    } else {
        (&right, &left)
    };
    assert!(runtime.is_active(&winner.name));
    assert!(!runtime.is_active(&loser.name));

    // Only the publisher can egress.
    let answer = post_activity(&router, &winner.name, "winner-1").await?;
    assert!(stored_one(&answer), "publisher inbound: {answer:?}");
    let sends = teams.sends();
    assert!(
        teams.egress(&winner.name).await.is_ok(),
        "the publisher egresses"
    );
    assert_eq!(teams.sends(), sends + 1);
    assert!(
        teams.egress(&loser.name).await.is_err(),
        "the refused channel cannot egress"
    );
    let answer = post_activity(&router, &loser.name, "loser-1").await?;
    assert!(not_active(&answer), "refused channel inbound: {answer:?}");
    assert_eq!(teams.sends(), sends + 1);

    // A same-channel replacement is not refused by its own reservation and keeps egress.
    let replaced = runtime.activate(winner).await;
    assert!(replaced.is_ok(), "same-channel replacement: {replaced:?}");
    let answer = post_activity(&router, &winner.name, "winner-2").await?;
    assert!(stored_one(&answer), "replacement inbound: {answer:?}");
    assert!(
        teams.egress(&winner.name).await.is_ok(),
        "the replacement egresses"
    );
    assert_eq!(teams.sends(), sends + 2);

    // An activity whose service URL is no usable root is delivered and clears the route.
    let (token, service) = unusable_token();
    let body = Body::from(activity("unusable-root", &service));
    let answer = post(&router, &winner.name, Some(&token), body).await?;
    assert!(
        stored_one(&answer),
        "unusable-root activity is delivered: {answer:?}"
    );
    assert!(
        teams.egress(&winner.name).await.is_err(),
        "the route was cleared"
    );
    assert_eq!(
        teams.sends(),
        sends + 2,
        "no request without a verified route"
    );

    // Retiring the channel refuses a request verified with its old value.
    runtime.deactivate(&winner.name, Some(winner)).await;
    assert!(!runtime.is_active(&winner.name));
    let answer = post_activity(&router, &winner.name, "after-retire").await?;
    assert!(not_active(&answer), "retired channel: {answer:?}");
    let stored = teams.rig.stored(winner.id).await?;
    ensure!(
        stored
            .iter()
            .all(|row| row["platform_message_id"] != json!("after-retire")),
        "nothing stored after retirement"
    );
    Ok(())
}
