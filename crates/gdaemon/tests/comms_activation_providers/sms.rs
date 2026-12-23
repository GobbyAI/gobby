//! A6.3: Twilio signs over the admitted public URL with the store token.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use axum::Router;
use axum::extract::Request;
use axum::http::header::AUTHORIZATION;
use axum::response::Json;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use gobby_comms::adapter::{OutboundAttachment, OutboundMessage};
use gobby_comms::model::ChannelConfig;
use gobby_comms::runtime::ActiveChannels;
use gobby_daemon::comms_activation::providers::LoopbackEndpoints;
use ring::hmac;
use serde_json::{Map, Value, json};

use super::fixtures::{Rig, RigOptions, channel};

const TOKEN_NAME: &str = "A6_TWILIO_TOKEN";
const TOKEN: &str = "synthetic-twilio-token";
const ACCOUNT: &str = "AC0000synthetic";
const CHANNEL_URL: &str = "https://hooks.example.test/sms/a";
const BASE: &str = "https://public.example.test";
const MOVED_BASE: &str = "https://moved.example.test";

/// One request a loopback provider fake received.
#[derive(Clone, Debug)]
pub(super) struct Seen {
    pub(super) path: String,
    pub(super) authorization: Option<String>,
    pub(super) body: Vec<u8>,
}

/// A loopback provider fake that records every request and answers by path.
pub(super) struct FakeHttp {
    pub(super) address: SocketAddr,
    seen: Arc<Mutex<Vec<Seen>>>,
}

impl FakeHttp {
    pub(super) async fn start(answer: fn(&str) -> Value) -> Result<Self> {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let recorder = Arc::clone(&seen);
        let router = Router::new().fallback(move |request: Request| {
            let recorder = Arc::clone(&recorder);
            async move {
                let path = request.uri().path().to_owned();
                let authorization = request
                    .headers()
                    .get(AUTHORIZATION)
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_owned);
                let body = axum::body::to_bytes(request.into_body(), 1 << 20)
                    .await
                    .map(|bytes| bytes.to_vec())
                    .unwrap_or_default();
                let reply = answer(&path);
                recorder.lock().expect("fake recorder").push(Seen {
                    path,
                    authorization,
                    body,
                });
                Json(reply)
            }
        });
        let address = Rig::serve(router).await?;
        Ok(Self { address, seen })
    }

    pub(super) fn seen(&self) -> Vec<Seen> {
        self.seen.lock().expect("fake recorder").clone()
    }
}

/// POSTs `body` to the served router's webhook route for `name`.
pub(super) async fn post(
    router: SocketAddr,
    name: &str,
    headers: &[(&str, String)],
    body: Vec<u8>,
) -> Result<(u16, String)> {
    let mut request = reqwest::Client::new()
        .post(format!("http://{router}/api/comms/webhooks/{name}"))
        .body(body);
    for (header, value) in headers {
        request = request.header(*header, value);
    }
    let response = request.send().await?;
    let status = response.status().as_u16();
    Ok((status, response.text().await?))
}

/// Twilio's signature: base64 HMAC-SHA1 of the URL and the sorted form fields.
pub(super) fn twilio_signature(token: &str, url: &str, form: &[u8]) -> String {
    let fields: BTreeMap<String, String> = form_urlencoded::parse(form).into_owned().collect();
    let mut signed = url.to_owned();
    for (name, value) in &fields {
        signed.push_str(name);
        signed.push_str(value);
    }
    let key = hmac::Key::new(hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY, token.as_bytes());
    STANDARD.encode(hmac::sign(&key, signed.as_bytes()).as_ref())
}

fn form(sid: &str, body: &str) -> Vec<u8> {
    form_urlencoded::Serializer::new(String::new())
        .append_pair("From", "+15551230000")
        .append_pair("To", "+15550000001")
        .append_pair("Body", body)
        .append_pair("MessageSid", sid)
        .finish()
        .into_bytes()
}

fn signed(token: &str, url: &str, form: &[u8]) -> Vec<(&'static str, String)> {
    vec![
        (
            "content-type",
            "application/x-www-form-urlencoded".to_owned(),
        ),
        ("x-twilio-signature", twilio_signature(token, url, form)),
    ]
}

fn sms(name: &str, webhook_url: Option<&str>, auth_token: &str) -> ChannelConfig {
    let mut config = Map::from_iter([
        ("auth_token".into(), json!(auth_token)),
        ("account_sid".into(), json!(ACCOUNT)),
        ("from_number".into(), json!("+15550000001")),
    ]);
    if let Some(url) = webhook_url {
        config.insert("webhook_url".into(), json!(url));
    }
    channel(name, "sms", Value::Object(config))
}

fn twilio_answer(_: &str) -> Value {
    json!({"sid": "SM0000synthetic"})
}

fn outbound(destination: &str) -> OutboundMessage {
    OutboundMessage {
        platform_destination: destination.into(),
        content: "synthetic media caption".into(),
        content_type: "text".into(),
        platform_thread_id: None,
        id: None,
        session_id: None,
        metadata: Map::new(),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn twilio_uses_configured_public_url_and_store_token() -> Result<()> {
    let twilio = FakeHttp::start(twilio_answer).await?;
    let rig = Rig::compose(RigOptions {
        endpoints: LoopbackEndpoints {
            sms: Some(twilio.address),
            ..Default::default()
        },
        base_url: None,
        operator: None,
    })?;
    let router = Rig::serve(rig.router()).await?;
    rig.seed_secret(TOKEN_NAME, TOKEN).await?;
    let reference = format!("$secret:{TOKEN_NAME}");
    let runtime = rig.activation.runtime();

    // The channel's own public URL.
    let own = sms("sms-own", Some(CHANNEL_URL), &reference);
    rig.seed_channel(&own).await?;
    runtime
        .activate(&own)
        .await
        .expect("Twilio activates with its configured webhook_url");
    let body = form("SM100", "first synthetic text");
    let (status, _) = post(router, "sms-own", &signed(TOKEN, CHANNEL_URL, &body), body).await?;
    assert_eq!(
        status, 200,
        "signed over the channel URL with the store token"
    );
    let rows = rig.stored(own.id).await?;
    assert_eq!(rows.len(), 1, "stored once under the verified channel");
    assert_eq!(rows[0]["content"], "first synthetic text");

    // No URL from either source: inactive, and Twilio untouched.
    let missing = sms("sms-missing", None, &reference);
    rig.seed_channel(&missing).await?;
    assert!(runtime.activate(&missing).await.is_err(), "no public URL");
    assert!(!runtime.is_active("sms-missing"));

    // Both sources invalid.
    for (name, url) in [
        ("sms-relative", "/api/comms/webhooks/sms-relative"),
        (
            "sms-userinfo",
            "https://user@hooks.example.test/sms/userinfo",
        ),
    ] {
        let invalid = sms(name, Some(url), &reference);
        rig.seed_channel(&invalid).await?;
        assert!(
            runtime.activate(&invalid).await.is_err(),
            "{name} is refused"
        );
        assert!(!runtime.is_active(name), "{name} stays inactive");
    }
    rig.set_base_url("not a url");
    let bad_base = sms("sms-bad-base", None, &reference);
    rig.seed_channel(&bad_base).await?;
    assert!(runtime.activate(&bad_base).await.is_err(), "invalid base");
    assert!(!runtime.is_active("sms-bad-base"));
    assert!(
        twilio.seen().is_empty(),
        "no refused channel reached Twilio"
    );

    // The base plus the route path.
    rig.set_base_url(BASE);
    let based = sms("sms-based", None, &reference);
    rig.seed_channel(&based).await?;
    runtime.activate(&based).await.expect("base URL activates");
    let admitted = format!("{BASE}/api/comms/webhooks/sms-based");
    let body = form("SM200", "based synthetic text");
    let (status, _) = post(router, "sms-based", &signed(TOKEN, &admitted, &body), body).await?;
    assert_eq!(status, 200, "signed over the admitted base URL");

    // A base change without reactivation keeps the admitted URL.
    rig.set_base_url(MOVED_BASE);
    let body = form("SM201", "still the admitted URL");
    let (status, _) = post(router, "sms-based", &signed(TOKEN, &admitted, &body), body).await?;
    assert_eq!(
        status, 200,
        "verification still signs over the admitted URL"
    );
    let moved = format!("{MOVED_BASE}/api/comms/webhooks/sms-based");
    let body = form("SM202", "signed over the moved base");
    let (status, _) = post(router, "sms-based", &signed(TOKEN, &moved, &body), body).await?;
    assert_eq!(status, 400, "the new base is not admitted");

    // A URL taken from the request's own host headers is never signed over.
    let forged = "http://forged.example.test/api/comms/webhooks/sms-based";
    let body = form("SM203", "forged host");
    let mut headers = signed(TOKEN, forged, &body);
    headers.extend([
        ("host", "forged.example.test".to_owned()),
        ("x-forwarded-host", "forged.example.test".to_owned()),
        ("x-forwarded-proto", "http".to_owned()),
        ("x-original-url", forged.to_owned()),
        ("x-gobby-webhook-url", forged.to_owned()),
    ]);
    let (status, _) = post(router, "sms-based", &headers, body).await?;
    assert_eq!(status, 400, "a header-derived URL is refused");
    let rows = rig.stored(based.id).await?;
    assert_eq!(
        rows.len(),
        2,
        "only the two admitted-URL requests are stored"
    );

    // A bare auth_token, and a raw webhook_secret: inactive, and their requests refused.
    let bare = sms("sms-bare", Some(CHANNEL_URL), TOKEN);
    rig.seed_channel(&bare).await?;
    assert!(runtime.activate(&bare).await.is_err(), "bare auth_token");
    let body = form("SM300", "bare token");
    let (status, _) = post(router, "sms-bare", &signed(TOKEN, CHANNEL_URL, &body), body).await?;
    assert_eq!(status, 400, "an inactive channel refuses");
    assert!(rig.stored(bare.id).await?.is_empty());
    let mut raw = sms("sms-raw", Some(CHANNEL_URL), &reference);
    raw.webhook_secret = Some("synthetic-raw-hook".into());
    rig.seed_channel(&raw).await?;
    assert!(runtime.activate(&raw).await.is_err(), "raw webhook_secret");
    let body = form("SM301", "raw secret");
    let headers = signed("synthetic-raw-hook", CHANNEL_URL, &body);
    let (status, _) = post(router, "sms-raw", &headers, body).await?;
    assert_eq!(
        status, 400,
        "a raw webhook_secret is never the raw signing key"
    );
    assert!(rig.stored(raw.id).await?.is_empty());

    // URL media egress uses Basic auth with the store token; local bytes never leave.
    let adapter = runtime
        .active_channel("sms-own")
        .expect("published SMS channel")
        .adapter;
    let media = OutboundAttachment {
        filename: "synthetic.png".into(),
        content_type: "image/png".into(),
        platform_url: Some("https://media.example.test/synthetic.png".into()),
    };
    let sid = adapter
        .send_attachment(&outbound("+15551230000"), &media, b"")
        .await
        .expect("URL media send");
    assert_eq!(sid.as_deref(), Some("SM0000synthetic"));
    let seen = twilio.seen();
    assert_eq!(seen.len(), 1, "one Twilio request");
    assert_eq!(
        seen[0].path,
        format!("/2010-04-01/Accounts/{ACCOUNT}/Messages.json")
    );
    let basic = format!("Basic {}", STANDARD.encode(format!("{ACCOUNT}:{TOKEN}")));
    assert_eq!(seen[0].authorization.as_deref(), Some(basic.as_str()));
    let fields: BTreeMap<String, String> =
        form_urlencoded::parse(&seen[0].body).into_owned().collect();
    assert_eq!(
        fields.get("MediaUrl").map(String::as_str),
        Some("https://media.example.test/synthetic.png")
    );
    let local = OutboundAttachment {
        platform_url: None,
        ..media
    };
    assert!(
        adapter
            .send_attachment(&outbound("+15551230000"), &local, b"local bytes")
            .await
            .is_err(),
        "local bytes are refused"
    );
    assert_eq!(twilio.seen().len(), 1, "refused before any I/O");
    Ok(())
}
