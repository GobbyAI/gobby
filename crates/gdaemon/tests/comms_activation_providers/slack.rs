//! A6.4 and A6.6: Slack verification, egress and generation-bound ingress.

use std::convert::Infallible;
use std::fmt::Write as _;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, UNIX_EPOCH};

use anyhow::{Context, Result};
use axum::body::{Body, Bytes};
use axum::http::Request;
use gobby_comms::adapter::{InboundMessage, OutboundMessage, PlatformIdentity};
use gobby_comms::model::ChannelConfig;
use gobby_comms::polling::InboundSink;
use gobby_comms::runtime::ActiveChannels;
use gobby_daemon::comms_activation::providers::{LiveTeamsKeys, LoopbackEndpoints};
use ring::hmac;
use serde_json::{Map, Value, json};
use tokio::sync::{Notify, oneshot};
use tokio::time::timeout;
use tower_service::Service;

use super::fixtures::{Recorder, Rig, RigOptions, WAIT, channel, set_clock};
use super::sms::{FakeHttp, post};

const BOT_NAME: &str = "A6_SLACK_BOT";
const BOT: &str = "synthetic-slack-bot";
const SIGNING_NAME: &str = "A6_SLACK_SIGNING";
const SIGNING: &str = "synthetic-slack-signing";
const HOOK_NAME: &str = "A6_SLACK_HOOK";
const SHARED_NAME: &str = "A6_SLACK_SHARED";
/// The pinned ingress clock, in seconds since the epoch.
const NOW: u64 = 1_800_000_000;

fn slack_answer(path: &str) -> Value {
    match path {
        "/auth.test" => json!({"ok": true, "user_id": "UBOT0000"}),
        "/chat.postMessage" => json!({"ok": true, "ts": "1800000000.000900"}),
        _ => json!({"ok": false, "error": "unknown_method"}),
    }
}

/// Slack's `v0` signature over `v0:{timestamp}:{body}`.
fn slack_signature(secret: &str, timestamp: u64, body: &[u8]) -> String {
    let key = hmac::Key::new(hmac::HMAC_SHA256, secret.as_bytes());
    let mut context = hmac::Context::with_key(&key);
    context.update(format!("v0:{timestamp}:").as_bytes());
    context.update(body);
    let mut signature = String::from("v0=");
    for byte in context.sign().as_ref() {
        write!(signature, "{byte:02x}").expect("write to a string");
    }
    signature
}

fn signed(secret: &str, timestamp: u64, body: &[u8]) -> Vec<(&'static str, String)> {
    vec![
        ("content-type", "application/json".to_owned()),
        ("x-slack-request-timestamp", timestamp.to_string()),
        (
            "x-slack-signature",
            slack_signature(secret, timestamp, body),
        ),
    ]
}

fn event(team: &str, app: &str, ts: &str, text: &str) -> Vec<u8> {
    serde_json::to_vec(&json!({
        "type": "event_callback",
        "team_id": team,
        "api_app_id": app,
        "event": {
            "type": "message",
            "channel": "C0000SYNTH",
            "user": "U0000SYNTH",
            "text": text,
            "ts": ts,
        },
    }))
    .expect("serialize synthetic event")
}

fn slack(name: &str, team: &str, app: &str, signing: &str) -> ChannelConfig {
    channel(
        name,
        "slack",
        json!({
            "bot_token": format!("$secret:{BOT_NAME}"),
            "signing_secret": signing,
            "team_id": team,
            "api_app_id": app,
        }),
    )
}

fn reference(name: &str) -> String {
    format!("$secret:{name}")
}

fn slack_rig_options(api: &FakeHttp) -> RigOptions {
    RigOptions {
        endpoints: LoopbackEndpoints {
            slack_api: Some(format!("http://{}/", api.address)),
            ..Default::default()
        },
        base_url: None,
        operator: None,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slack_verification_and_egress_use_one_channel() -> Result<()> {
    set_clock(UNIX_EPOCH + Duration::from_secs(NOW));
    let api = FakeHttp::start(slack_answer).await?;
    let rig = Rig::compose(slack_rig_options(&api))?;
    let router = Rig::serve(rig.router()).await?;
    rig.seed_secret(BOT_NAME, BOT).await?;
    rig.seed_secret(SIGNING_NAME, SIGNING).await?;
    let runtime = rig.activation.runtime();

    let primary = slack("slack-a", "T0000ONE", "A0000ONE", &reference(SIGNING_NAME));
    rig.seed_channel(&primary).await?;
    runtime
        .activate(&primary)
        .await
        .expect("Slack activates with store-only credentials");
    let auth: Vec<_> = api
        .seen()
        .into_iter()
        .filter(|seen| seen.path == "/auth.test")
        .collect();
    assert_eq!(auth.len(), 1, "auth.test is hit once");
    let bearer = format!("Bearer {BOT}");
    assert_eq!(auth[0].authorization.as_deref(), Some(bearer.as_str()));

    // A signed event with the installed team and app is stored under this channel.
    let body = event("T0000ONE", "A0000ONE", "1800000000.000100", "verified text");
    let (status, _) = post(router, "slack-a", &signed(SIGNING, NOW, &body), body).await?;
    assert_eq!(status, 200, "signed with the store signing_secret");
    let rows = rig.stored(primary.id).await?;
    assert_eq!(rows.len(), 1, "stored once under the verified channel ID");
    assert_eq!(rows[0]["content"], "verified text");

    // Wrong signature, stale timestamp, another channel's team: refused.
    let body = event(
        "T0000ONE",
        "A0000ONE",
        "1800000000.000200",
        "wrong signature",
    );
    let (status, _) = post(
        router,
        "slack-a",
        &signed("synthetic-wrong", NOW, &body),
        body,
    )
    .await?;
    assert_eq!(status, 400, "a wrong signature is refused");
    let body = event("T0000ONE", "A0000ONE", "1800000000.000300", "stale");
    let stale = NOW - 600;
    let (status, _) = post(router, "slack-a", &signed(SIGNING, stale, &body), body).await?;
    assert_eq!(status, 400, "a stale timestamp is refused");
    let body = event("T0000TWO", "A0000ONE", "1800000000.000400", "other team");
    let (status, _) = post(router, "slack-a", &signed(SIGNING, NOW, &body), body).await?;
    assert_eq!(status, 400, "another channel's team_id is refused");
    assert_eq!(
        rig.stored(primary.id).await?.len(),
        1,
        "nothing more stored"
    );

    // url_verification is echoed.
    let body = serde_json::to_vec(&json!({
        "type": "url_verification",
        "challenge": "synthetic-challenge",
    }))?;
    let (status, text) = post(router, "slack-a", &signed(SIGNING, NOW, &body), body).await?;
    assert_eq!((status, text.as_str()), (200, "synthetic-challenge"));

    // A bare signing_secret, or a raw webhook_secret: inactive, and their requests refused.
    let bare = slack(
        "slack-bare",
        "T0000BARE",
        "A0000BARE",
        "synthetic-bare-signing",
    );
    rig.seed_channel(&bare).await?;
    assert!(
        runtime.activate(&bare).await.is_err(),
        "bare signing_secret"
    );
    let body = event("T0000BARE", "A0000BARE", "1800000000.000500", "bare");
    let headers = signed("synthetic-bare-signing", NOW, &body);
    let (status, _) = post(router, "slack-bare", &headers, body).await?;
    assert_eq!(status, 400, "an inactive channel refuses");
    assert!(rig.stored(bare.id).await?.is_empty());
    let mut raw = slack(
        "slack-raw",
        "T0000RAW",
        "A0000RAW",
        &reference(SIGNING_NAME),
    );
    raw.webhook_secret = Some("synthetic-raw-hook".into());
    rig.seed_channel(&raw).await?;
    assert!(runtime.activate(&raw).await.is_err(), "raw webhook_secret");
    let body = event("T0000RAW", "A0000RAW", "1800000000.000600", "raw");
    let headers = signed("synthetic-raw-hook", NOW, &body);
    let (status, _) = post(router, "slack-raw", &headers, body).await?;
    assert_eq!(status, 400, "a raw webhook_secret is refused");
    assert!(rig.stored(raw.id).await?.is_empty());

    // A `$secret:` webhook_secret verifies with the store value admitted at activation.
    rig.seed_secret(HOOK_NAME, "synthetic-hook-one").await?;
    let mut hooked = slack(
        "slack-hook",
        "T0000HOOK",
        "A0000HOOK",
        &reference(SIGNING_NAME),
    );
    hooked.webhook_secret = Some(reference(HOOK_NAME));
    rig.seed_channel(&hooked).await?;
    runtime
        .activate(&hooked)
        .await
        .expect("store webhook_secret");
    let body = event("T0000HOOK", "A0000HOOK", "1800000000.000700", "hook one");
    let headers = signed("synthetic-hook-one", NOW, &body);
    let (status, _) = post(router, "slack-hook", &headers, body).await?;
    assert_eq!(status, 200, "the store webhook_secret verifies");
    rig.seed_secret(HOOK_NAME, "synthetic-hook-two").await?;
    let body = event("T0000HOOK", "A0000HOOK", "1800000000.000800", "still one");
    let headers = signed("synthetic-hook-one", NOW, &body);
    let (status, _) = post(router, "slack-hook", &headers, body).await?;
    assert_eq!(
        status, 200,
        "rotation without reactivation keeps the admitted value"
    );
    let body = event("T0000HOOK", "A0000HOOK", "1800000000.000900", "rotated");
    let headers = signed("synthetic-hook-two", NOW, &body);
    let (status, _) = post(router, "slack-hook", &headers, body).await?;
    assert_eq!(status, 400, "the unadmitted rotated value is refused");
    assert_eq!(rig.stored(hooked.id).await?.len(), 2);

    // Outbound reaches chat.postMessage with the selected bot token.
    let adapter = runtime
        .active_channel("slack-a")
        .expect("published Slack channel")
        .adapter;
    let sent = adapter
        .outbound(&OutboundMessage {
            platform_destination: "C0000SYNTH".into(),
            content: "synthetic reply".into(),
            content_type: "text".into(),
            platform_thread_id: None,
            id: None,
            session_id: None,
            metadata: Map::new(),
        })
        .await
        .expect("Slack outbound");
    assert_eq!(sent.as_deref(), Some("1800000000.000900"));
    let posts: Vec<_> = api
        .seen()
        .into_iter()
        .filter(|seen| seen.path == "/chat.postMessage")
        .collect();
    assert_eq!(posts.len(), 1);
    assert_eq!(posts[0].authorization.as_deref(), Some(bearer.as_str()));
    let payload: Value = serde_json::from_slice(&posts[0].body)?;
    assert_eq!(payload["channel"], "C0000SYNTH");
    assert_eq!(payload["text"], "synthetic reply");
    Ok(())
}

/// A request whose headers are sent at once and whose body waits for `release`. `polled`
/// fires when ingress first reads the body, after it selected the channel.
fn held_request(
    name: &str,
    headers: &[(&str, String)],
    body: Vec<u8>,
    polled: Arc<Notify>,
    release: oneshot::Receiver<()>,
) -> Result<Request<Body>> {
    let stream = futures_util::stream::once(async move {
        polled.notify_one();
        let _ = release.await;
        Ok::<Bytes, Infallible>(Bytes::from(body))
    });
    let mut request = Request::builder()
        .method("POST")
        .uri(format!("/api/comms/webhooks/{name}"));
    for (header, value) in headers {
        request = request.header(*header, value);
    }
    Ok(request.body(Body::from_stream(stream))?)
}

/// Waits, without wall sleeps, until `name` is no longer published.
async fn until_inactive(rig: &Rig, name: &str) -> Result<()> {
    timeout(WAIT, async {
        while rig.activation.runtime().is_active(name) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .context("the retirement removed the published channel")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ingress_credentials_and_admission_bind_to_the_captured_generation() -> Result<()> {
    set_clock(UNIX_EPOCH + Duration::from_secs(NOW));
    let api = FakeHttp::start(slack_answer).await?;
    let rig = Rig::compose(slack_rig_options(&api))?;
    let router = Rig::serve(rig.router()).await?;
    rig.seed_secret(BOT_NAME, BOT).await?;
    rig.seed_secret(SHARED_NAME, "synthetic-shared-one").await?;
    let runtime = rig.activation.runtime();

    let first = slack("slack-one", "T0000ONE", "A0000ONE", &reference(SHARED_NAME));
    let second = slack("slack-two", "T0000TWO", "A0000TWO", &reference(SHARED_NAME));
    rig.seed_channel(&first).await?;
    rig.seed_channel(&second).await?;
    runtime
        .activate(&first)
        .await
        .expect("channel 1 activates with the shared store reference");
    runtime
        .activate(&second)
        .await
        .expect("channel 2 activates with the shared store reference");

    // Staggered rotation: only channel 1 is reactivated.
    rig.seed_secret(SHARED_NAME, "synthetic-shared-two").await?;
    runtime
        .activate(&first)
        .await
        .expect("channel 1 reactivates");
    let cases = [
        (
            "slack-one",
            "T0000ONE",
            "A0000ONE",
            "synthetic-shared-two",
            200,
        ),
        (
            "slack-one",
            "T0000ONE",
            "A0000ONE",
            "synthetic-shared-one",
            400,
        ),
        (
            "slack-two",
            "T0000TWO",
            "A0000TWO",
            "synthetic-shared-one",
            200,
        ),
        (
            "slack-two",
            "T0000TWO",
            "A0000TWO",
            "synthetic-shared-two",
            400,
        ),
    ];
    for (index, (name, team, app, secret, expected)) in cases.into_iter().enumerate() {
        let ts = format!("1800000000.00{index}100");
        let body = event(team, app, &ts, "staggered");
        let (status, _) = post(router, name, &signed(secret, NOW, &body), body).await?;
        assert_eq!(status, expected, "{name} with {secret}");
    }
    assert!(runtime.is_active("slack-one") && runtime.is_active("slack-two"));
    assert_eq!(rig.stored(first.id).await?.len(), 1);
    assert_eq!(rig.stored(second.id).await?.len(), 1);

    // A held request across a same-ID replacement is refused and stores nothing.
    let polled = Arc::new(Notify::new());
    let (release, released) = oneshot::channel();
    let body = event("T0000ONE", "A0000ONE", "1800000000.005100", "held");
    let request = held_request(
        "slack-one",
        &signed("synthetic-shared-two", NOW, &body),
        body,
        Arc::clone(&polled),
        released,
    )?;
    let mut service = rig.router();
    let held = tokio::spawn(async move {
        std::future::poll_fn(|cx| Service::<Request<Body>>::poll_ready(&mut service, cx))
            .await
            .expect("router ready");
        service.call(request).await.expect("router answers")
    });
    timeout(WAIT, polled.notified())
        .await
        .context("ingress selected the channel and began reading the body")?;
    rig.seed_secret(SHARED_NAME, "synthetic-shared-three")
        .await?;
    runtime
        .activate(&first)
        .await
        .expect("channel 1 is replaced");
    release.send(()).expect("held body released");
    let response = timeout(WAIT, held)
        .await
        .context("held request answers")??;
    assert_eq!(
        response.status().as_u16(),
        500,
        "the retired generation refuses"
    );
    assert_eq!(rig.stored(first.id).await?.len(), 1, "nothing stored");
    let body = event("T0000ONE", "A0000ONE", "1800000000.005200", "old value");
    let headers = signed("synthetic-shared-two", NOW, &body);
    let (status, _) = post(router, "slack-one", &headers, body).await?;
    assert_eq!(status, 400, "the replaced generation's value is refused");
    let body = event("T0000ONE", "A0000ONE", "1800000000.005300", "new value");
    let headers = signed("synthetic-shared-three", NOW, &body);
    let (status, _) = post(router, "slack-one", &headers, body).await?;
    assert_eq!(status, 200, "the new generation's value is stored");
    let rows = rig.stored(first.id).await?;
    assert_eq!(rows.len(), 2, "stored once");
    assert_eq!(rows[1]["content"], "new value");

    // An admitted write drains through the real sink before the retirement disconnects.
    let (admitted, gate) = runtime
        .admitting_channel("slack-one")
        .expect("published channel 1");
    let admission = gate.admit().expect("the published gate admits");
    let retiring = runtime.clone();
    let deactivation = tokio::spawn(async move {
        retiring.deactivate("slack-one", None).await;
    });
    until_inactive(&rig, "slack-one").await?;
    assert!(
        gate.admit().is_none(),
        "the retired gate refuses new admissions"
    );
    assert!(gate.draining(), "the admitted write holds the drain");
    let drained = InboundMessage {
        content: "drained value".into(),
        content_type: "text".into(),
        platform_message_id: Some("1800000000.005400".into()),
        platform_thread_id: None,
        platform_destination: "C0000SYNTH".into(),
        sender: Some(PlatformIdentity {
            platform_user_id: "U0000SYNTH".into(),
            display_name: None,
        }),
        attachments: Vec::new(),
        metadata: Map::new(),
    };
    rig.activation
        .inbound()
        .handle_verified_inbound("slack-one", admitted.config.id, vec![drained])
        .await
        .expect("the real sink stores the admitted write");
    let rows = rig.stored(first.id).await?;
    assert_eq!(rows.len(), 3, "the admitted write is stored exactly once");
    assert_eq!(rows[2]["content"], "drained value");
    assert!(
        !deactivation.is_finished(),
        "the drain waits for the admission"
    );
    let probe = OutboundMessage {
        platform_destination: "C0000SYNTH".into(),
        content: "probe".into(),
        content_type: "text".into(),
        platform_thread_id: None,
        id: None,
        session_id: None,
        metadata: Map::new(),
    };
    admitted
        .adapter
        .outbound(&probe)
        .await
        .expect("the draining generation has not disconnected");
    let posts = api.seen().len();
    drop(admission);
    timeout(WAIT, deactivation)
        .await
        .context("deactivate returns once the admission drops")??;
    assert!(
        admitted.adapter.outbound(&probe).await.is_err(),
        "the drained generation is disconnected"
    );
    assert_eq!(
        api.seen().len(),
        posts,
        "a disconnected adapter sends nothing"
    );
    assert!(!gate.draining(), "nothing is left to drain");
    assert!(runtime.is_active("slack-two"), "channel 2 is untouched");
    Ok(())
}

/// Amendment 19: a webhook write admitted before its request is dropped keeps its admission
/// across the store and ack, so the retirement drains it before it disconnects.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dropped_webhook_request_still_drains_its_admitted_write() -> Result<()> {
    set_clock(UNIX_EPOCH + Duration::from_secs(NOW));
    let api = FakeHttp::start(slack_answer).await?;
    let rig = Rig::compose(slack_rig_options(&api))?;
    rig.seed_secret(BOT_NAME, BOT).await?;
    rig.seed_secret(SIGNING_NAME, SIGNING).await?;
    let runtime = rig.activation.runtime().clone();
    let held = slack(
        "slack-held",
        "T0000ONE",
        "A0000ONE",
        &reference(SIGNING_NAME),
    );
    rig.seed_channel(&held).await?;
    let activated = runtime.activate(&held).await;
    assert!(
        activated.is_ok(),
        "Slack activates for the held-store witness: {activated:?}"
    );
    let (admitted, gate) = runtime
        .admitting_channel("slack-held")
        .expect("published channel");

    // The ingress composition over an in-memory sink that holds the store once entered.
    let recorder = Arc::new(Recorder::default());
    recorder.held.store(true, Ordering::SeqCst);
    let router = rig.router_with_sink(Arc::new(LiveTeamsKeys::default()), recorder.clone());
    let ts = "1800000000.006100";
    let body = event("T0000ONE", "A0000ONE", ts, "held store");
    let mut request = Request::builder()
        .method("POST")
        .uri("/api/comms/webhooks/slack-held");
    for (header, value) in signed(SIGNING, NOW, &body) {
        request = request.header(header, value);
    }
    let request = request.body(Body::from(body))?;
    let entered = recorder.entered.notified();
    let mut service = router;
    let call = tokio::spawn(async move {
        std::future::poll_fn(|cx| Service::<Request<Body>>::poll_ready(&mut service, cx))
            .await
            .expect("router ready");
        service.call(request).await
    });
    timeout(WAIT, entered)
        .await
        .context("the admitted request entered the held store")?;

    // The client goes away mid-write: the request future is dropped.
    call.abort();
    let dropped = call.await;
    assert!(
        dropped.is_err_and(|error| error.is_cancelled()),
        "the request future was dropped mid-write"
    );
    let retiring = runtime.clone();
    let deactivation = tokio::spawn(async move {
        retiring.deactivate("slack-held", None).await;
    });
    until_inactive(&rig, "slack-held").await?;
    assert!(
        gate.draining(),
        "the dropped request's admitted write still holds the drain"
    );
    assert!(
        !deactivation.is_finished(),
        "deactivate waits for the admitted write"
    );
    assert!(recorder.ids().is_empty(), "the held store has not written");
    let probe = OutboundMessage {
        platform_destination: "C0000SYNTH".into(),
        content: "probe".into(),
        content_type: "text".into(),
        platform_thread_id: None,
        id: None,
        session_id: None,
        metadata: Map::new(),
    };
    admitted
        .adapter
        .outbound(&probe)
        .await
        .expect("the draining generation has not disconnected");

    recorder.release.notify_one();
    timeout(WAIT, deactivation)
        .await
        .context("deactivate returns once the admitted write ends")??;
    assert_eq!(
        recorder.ids(),
        vec![Some(ts.to_owned())],
        "the admitted write is stored exactly once, before the drain ends"
    );
    assert!(!gate.draining(), "nothing is left to drain");
    assert!(
        admitted.adapter.outbound(&probe).await.is_err(),
        "the drained generation is disconnected"
    );
    Ok(())
}
