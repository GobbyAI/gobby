//! OAuth email activation through the daemon, with a loopback token server and SMTP peer.

#[allow(dead_code)] // This suite uses a subset of the fake peer.
#[path = "../../../gcomms/src/email/test_smtp.rs"]
mod test_smtp;

mod recorded_sends;

use std::collections::BTreeMap;
use std::io::{ErrorKind, Write};
use std::net::{SocketAddr, TcpListener};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use axum::Router;
use axum::body::Bytes;
use axum::http::{StatusCode, Uri};
use base64::{Engine, engine::general_purpose::STANDARD};
use gobby_comms::adapter::OutboundMessage;
use gobby_comms::model::ChannelConfig;
use gobby_comms::runtime::ActiveChannels;
use gobby_daemon::comms_activation::providers::LoopbackEndpoints;
use serde_json::{Map, json};
use tokio::time::timeout;

use super::fixtures::{Rig, RigOptions, WAIT, channel};
use test_smtp::FakeSmtp;

const CHANNEL: &str = "a8-oauth-mail";
const SENDER: &str = "mail-fixture@example.test";
const CONTROL: &str = "log capture is live";
// Form encoding changes the `&` in each value.
const CLIENT_ID: &str = "fixture&client&id";
const CLIENT_SECRET: &str = "fixture&client&value";
const REFRESH_TOKEN: &str = "fixture&refresh&value";
const ISSUED_TOKEN: &str = "fixture-issued-value";

/// A loopback token server with one fixed answer. It records each request's path and body.
struct TokenServer {
    address: SocketAddr,
    seen: Arc<Mutex<Vec<(String, Bytes)>>>,
}

impl TokenServer {
    async fn start(status: StatusCode, answer: String) -> Result<Self> {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let recorder = Arc::clone(&seen);
        let router = Router::new().fallback(move |uri: Uri, body: Bytes| {
            recorder
                .lock()
                .expect("token recorder")
                .push((uri.path().to_owned(), body));
            std::future::ready((status, answer.clone()))
        });
        let address = Rig::serve(router).await?;
        Ok(Self { address, seen })
    }

    fn seen(&self) -> Vec<(String, Bytes)> {
        self.seen.lock().expect("token recorder").clone()
    }
}

/// The address the channel's own `oauth2_token_url` names. Nothing may connect to it: the
/// exchange goes to the loopback address the composition was given.
struct ConfiguredEndpoint(TcpListener);

impl ConfiguredEndpoint {
    fn bind() -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        Ok(Self(listener))
    }

    fn assert_untouched(&self) {
        let accepted = self.0.accept().map(|_| ()).map_err(|error| error.kind());
        assert_eq!(
            accepted,
            Err(ErrorKind::WouldBlock),
            "the exchange must not use the channel's own address"
        );
    }
}

struct LogBuffer(Arc<Mutex<Vec<u8>>>);

impl Write for LogBuffer {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().expect("log buffer").extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Captures this thread's tracing at TRACE until the guard drops.
fn capture() -> (Arc<Mutex<Vec<u8>>>, tracing::subscriber::DefaultGuard) {
    let logs = Arc::new(Mutex::new(Vec::new()));
    let writer = Arc::clone(&logs);
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_ansi(false)
        .with_writer(move || LogBuffer(Arc::clone(&writer)))
        .finish();
    let guard = tracing::subscriber::set_default(subscriber);
    tracing::trace!("{CONTROL}");
    (logs, guard)
}

fn xoauth2() -> String {
    STANDARD.encode(format!(
        "user={SENDER}\x01auth=Bearer {ISSUED_TOKEN}\x01\x01"
    ))
}

/// No credential, in plain or encoded form, is in the captured tracing or `errors`.
fn assert_private(logs: &Mutex<Vec<u8>>, errors: &[String]) -> Result<()> {
    let logs = String::from_utf8(logs.lock().expect("log buffer").clone())?;
    assert!(logs.contains(CONTROL), "the capture saw no control event");
    let mut values = vec![xoauth2()];
    for value in [CLIENT_ID, CLIENT_SECRET, REFRESH_TOKEN, ISSUED_TOKEN] {
        values.push(value.to_owned());
        values.push(form_urlencoded::byte_serialize(value.as_bytes()).collect());
        values.push(STANDARD.encode(value));
    }
    for value in &values {
        assert!(!logs.contains(value), "tracing exposed a credential");
        assert!(
            errors.iter().all(|error| !error.contains(value)),
            "an error exposed a credential"
        );
    }
    Ok(())
}

async fn oauth_rig(token: &TokenServer) -> Result<Rig> {
    let rig = Rig::compose(RigOptions {
        endpoints: LoopbackEndpoints {
            email_token: Some(token.address),
            ..Default::default()
        },
        base_url: None,
        operator: None,
    })?;
    for (name, value) in [
        ("A8_MAIL_CLIENT_ID", CLIENT_ID),
        ("A8_MAIL_CLIENT_SECRET", CLIENT_SECRET),
        ("A8_MAIL_REFRESH_TOKEN", REFRESH_TOKEN),
    ] {
        rig.seed_secret(name, value).await?;
    }
    Ok(rig)
}

fn oauth_channel(smtp: &FakeSmtp, configured: &ConfiguredEndpoint) -> Result<ChannelConfig> {
    let address = configured.0.local_addr()?;
    Ok(channel(
        CHANNEL,
        "email",
        json!({
            "smtp_host": "127.0.0.1",
            "smtp_port": smtp.port(),
            "from_address": SENDER,
            "allow_plaintext_credentials": true,
            "auth_method": "oauth2",
            "oauth2_client_id": "$secret:A8_MAIL_CLIENT_ID",
            "oauth2_client_secret": "$secret:A8_MAIL_CLIENT_SECRET",
            "oauth2_refresh_token": "$secret:A8_MAIL_REFRESH_TOKEN",
            "oauth2_token_url": format!("https://{address}/oauth/token"),
        }),
    ))
}

#[tokio::test]
async fn oauth_email_activates_and_sends_with_the_issued_token() -> Result<()> {
    let smtp = FakeSmtp::serve([]);
    let answer = json!({"access_token": ISSUED_TOKEN, "expires_in": 3600});
    let token = TokenServer::start(StatusCode::OK, answer.to_string()).await?;
    let configured = ConfiguredEndpoint::bind()?;
    let rig = oauth_rig(&token).await?;
    let config = oauth_channel(&smtp, &configured)?;

    let (logs, guard) = capture();
    let activated = timeout(WAIT, rig.activation.runtime().activate(&config)).await?;
    assert_eq!(
        activated.map_err(|error| error.to_string()),
        Ok(()),
        "activation"
    );
    let active = rig
        .activation
        .runtime()
        .active_channel(CHANNEL)
        .context("the OAuth channel is active")?;
    let message = OutboundMessage {
        platform_destination: "reader@example.test".into(),
        content: "synthetic OAuth send".into(),
        content_type: "text".into(),
        platform_thread_id: None,
        id: None,
        session_id: None,
        metadata: Map::new(),
    };
    let sent = timeout(WAIT, active.adapter.outbound(&message)).await?;
    drop(guard);
    assert!(sent?.is_some(), "the send answers with its message id");

    let requests = token.seen();
    assert_eq!(requests.len(), 1, "one exchange serves probe and send");
    let (path, body) = &requests[0];
    assert_eq!(path, "/oauth/token");
    let form: BTreeMap<_, _> = form_urlencoded::parse(body).into_owned().collect();
    let expected = [
        ("grant_type", "refresh_token"),
        ("client_id", CLIENT_ID),
        ("client_secret", CLIENT_SECRET),
        ("refresh_token", REFRESH_TOKEN),
    ]
    .map(|(key, value)| (key.to_owned(), value.to_owned()));
    assert_eq!(form, BTreeMap::from(expected));

    let sessions = smtp.finish();
    assert_eq!(sessions.len(), 2, "one probe and one send");
    let login = format!("AUTH XOAUTH2 {}", xoauth2());
    for session in &sessions {
        assert!(
            session.commands.contains(&login),
            "the SMTP peer did not receive the issued token"
        );
    }
    assert!(sessions[0].data.is_none(), "the probe sends no message");
    assert!(sessions[1].data.is_some(), "the send delivers a message");
    configured.assert_untouched();
    assert_private(&logs, &[])
}

#[tokio::test]
async fn refused_token_exchange_activates_nothing_and_exposes_nothing() -> Result<()> {
    let smtp = FakeSmtp::serve([]);
    let answer = json!({
        "error": "invalid_grant",
        "error_description": format!("{CLIENT_SECRET} {REFRESH_TOKEN}"),
    });
    let token = TokenServer::start(StatusCode::BAD_REQUEST, answer.to_string()).await?;
    let configured = ConfiguredEndpoint::bind()?;
    let rig = oauth_rig(&token).await?;
    let config = oauth_channel(&smtp, &configured)?;

    let (logs, guard) = capture();
    let error = timeout(WAIT, rig.activation.runtime().activate(&config))
        .await?
        .expect_err("a refused exchange must fail activation");
    drop(guard);

    assert_eq!(token.seen().len(), 1, "requests at the token server");
    assert_eq!(
        error.to_string(),
        "platform call failed: email token exchange request failed with HTTP 400"
    );
    assert!(!rig.activation.runtime().is_active(CHANNEL));
    assert!(smtp.finish().is_empty(), "the SMTP peer was reached");
    configured.assert_untouched();
    assert_private(&logs, &[error.to_string(), format!("{error:?}")])
}
