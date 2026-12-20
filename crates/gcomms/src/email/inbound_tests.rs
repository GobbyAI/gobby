use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::{Engine, engine::general_purpose::STANDARD};
use gobby_core::family::ConfigEpoch;
use serde_json::{Map, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::net::TcpStream;
use tokio::sync::{Notify, watch};
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::{
    ClientConfig, RootCertStore, crypto::ring::default_provider, pki_types::ServerName,
};
use uuid::Uuid;

use super::tests::fake_http;
use super::{EmailAdapter, imap_wire, inbound::RejectionDiagnostics, test_imap::Peer};
use crate::adapter::{
    AdapterError, ChannelAdapter, InboundAttachment, InboundDelivery, InboundMessage, SecretLookup,
};
use crate::attachment_send::ATTACHMENT_CAP_KEY;
use crate::model::ChannelConfig;
use crate::polling::{InboundSink, PollingManager, SinkError};
use crate::runtime::RetryPolicy;

const PASSWORD: &str = "fixture-imap-password";
const ACCOUNT: &str = "bot@example.test";
const FIRST: &[u8] = b"From: Alice <alice@example.test>\r\nSubject: First\r\nMessage-ID: <first@example.test>\r\n\r\nHello from Alice.\r\n";
const SECOND: &[u8] = b"From: Bob <bob@example.test>\r\nSubject: Second\r\nMessage-ID: <second@example.test>\r\n\r\nHello from Bob.\r\n";
const ATTACHMENT: &[u8] = b"From: Alice <alice@example.test>\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=fixture\r\n\r\n--fixture\r\nContent-Type: text/plain\r\n\r\nSee attached.\r\n--fixture\r\nContent-Type: application/octet-stream; name=notes.txt\r\nContent-Disposition: attachment; filename=notes.txt\r\nContent-Transfer-Encoding: base64\r\n\r\nYWJj\r\n--fixture--\r\n";

#[derive(Default)]
struct Secrets(Mutex<Vec<String>>);

impl SecretLookup for Secrets {
    fn resolve(&self, name: &str) -> Option<String> {
        self.0.lock().expect("lookups").push(name.to_owned());
        match name {
            "EMAIL_PASSWORD" => Some(PASSWORD.into()),
            "TEST_CLIENT_ID" => Some("fixture-client".into()),
            "TEST_CLIENT_SECRET" => Some("fixture-secret".into()),
            "TEST_REFRESH_TOKEN" => Some("fixture-refresh".into()),
            _ => None,
        }
    }
}

fn adapter(cap: u64) -> Arc<EmailAdapter> {
    let mut active_values = Map::new();
    active_values.insert(ATTACHMENT_CAP_KEY.to_owned(), json!(cap));
    let (_, config) = watch::channel(ConfigEpoch {
        revision: 1,
        active_values: Arc::new(active_values),
    });
    Arc::new(EmailAdapter::new(config))
}

fn channel(peer: &Peer) -> ChannelConfig {
    ChannelConfig {
        id: Uuid::nil(),
        channel_type: "email".into(),
        name: "fixture".into(),
        enabled: true,
        config_json: json!({
            "imap_host": "127.0.0.1",
            "imap_port": peer.port,
            "from_address": ACCOUNT,
        })
        .as_object()
        .expect("config")
        .clone(),
        webhook_secret: None,
    }
}

pub(super) enum TestTransport {
    PlainLoopback,
    Verified(RootCertStore),
    StandardRoots,
}

impl EmailAdapter {
    pub(super) async fn connect_imap_test(
        &self,
        channel: &ChannelConfig,
        _secrets: &dyn SecretLookup,
        transport: TestTransport,
        _allow_loopback_oauth: bool,
    ) -> Result<(), AdapterError> {
        let generation = self.invalidate();
        assert_eq!(channel.config_json["imap_host"], "127.0.0.1");
        let port = channel.config_json["imap_port"]
            .as_u64()
            .expect("test port");
        let port = u16::try_from(port).expect("loopback port");
        if let TestTransport::PlainLoopback = transport {
            let stream = TcpStream::connect(("127.0.0.1", port))
                .await
                .expect("fixture TCP");
            fixture_greeting(stream).await;
        } else {
            let roots = match transport {
                TestTransport::Verified(roots) => roots,
                TestTransport::StandardRoots => {
                    RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned())
                }
                TestTransport::PlainLoopback => unreachable!(),
            };
            let config = ClientConfig::builder_with_provider(Arc::new(default_provider()))
                .with_safe_default_protocol_versions()
                .expect("fixture TLS versions")
                .with_root_certificates(roots)
                .with_no_client_auth();
            let stream = TcpStream::connect(("127.0.0.1", port))
                .await
                .expect("fixture TCP");
            let name = ServerName::try_from("127.0.0.1").expect("fixture server name");
            let stream = TlsConnector::from(Arc::new(config))
                .connect(name, stream)
                .await
                .map_err(|_| AdapterError::Transient("IMAP handshake failed".into()))?;
            fixture_greeting(stream).await;
        }
        let mut state = self.state.lock().expect("email state lock");
        super::verify_generation(&state, generation)?;
        state.imap_probe_complete = true;
        Ok(())
    }
}

async fn fixture_greeting(stream: impl AsyncRead + Unpin) {
    let mut greeting = String::new();
    BufReader::new(stream)
        .read_line(&mut greeting)
        .await
        .expect("fixture greeting");
    assert!(greeting.starts_with("* OK "));
}

impl EmailAdapter {
    fn seed_imap_batch(&self, batch_id: u64, attachment: bool) -> InboundMessage {
        InboundMessage {
            content: "Hello from Alice.".into(),
            content_type: "text/plain".into(),
            platform_message_id: Some("first@example.test".into()),
            platform_thread_id: None,
            platform_destination: "alice@example.test".into(),
            sender: None,
            attachments: if attachment {
                vec![InboundAttachment {
                    platform_file_id: format!("{batch_id}:41:7:1"),
                    filename: Some("notes.txt".into()),
                    content_type: Some("application/octet-stream".into()),
                    media_type: None,
                }]
            } else {
                Vec::new()
            },
            metadata: Map::from_iter([
                ("imap_batch_id".into(), json!(batch_id)),
                ("imap_uidvalidity".into(), json!(41)),
                ("imap_uid".into(), json!(7)),
            ]),
        }
    }
}

async fn connect(email: &EmailAdapter, peer: &Peer) {
    email
        .connect_imap_test(
            &channel(peer),
            &Secrets::default(),
            TestTransport::PlainLoopback,
            false,
        )
        .await
        .expect("authenticated loopback IMAP adapter");
}

async fn poll(email: &EmailAdapter) -> Vec<InboundMessage> {
    email
        .inbound(InboundDelivery::Poll)
        .await
        .expect("IMAP poll")
}

fn message_ids(messages: &[InboundMessage]) -> Vec<&str> {
    messages
        .iter()
        .map(|message| message.platform_message_id.as_deref().expect("platform id"))
        .collect()
}

struct Sink {
    email: Arc<EmailAdapter>,
    peer: Arc<Peer>,
    calls: Mutex<Vec<Vec<InboundMessage>>>,
    ready: Notify,
    idle: Notify,
    fail_first: bool,
    store_max: usize,
    download: Option<PathBuf>,
}

impl Sink {
    fn manager(self: Arc<Self>) -> PollingManager {
        PollingManager::new(
            self,
            Duration::from_secs(1),
            RetryPolicy {
                base: Duration::from_millis(200),
                max: Duration::from_millis(400),
            },
        )
    }
}

impl InboundSink for Sink {
    fn handle_inbound<'a>(
        &'a self,
        _channel: &'a str,
        mut messages: Vec<InboundMessage>,
    ) -> AdapterCallForSink<'a, Vec<InboundMessage>> {
        Box::pin(async move {
            assert!(
                self.peer.seen().is_empty(),
                "STORE preceded sink acceptance"
            );
            let call = {
                let mut calls = self.calls.lock().expect("sink observations");
                calls.push(messages.clone());
                calls.len()
            };
            if let Some(path) = &self.download {
                let attachment = &messages[0].attachments[0];
                self.email.fetch_attachment(attachment, path, 3).await?;
            }
            self.ready.notify_one();
            if self.fail_first && call == 1 {
                return Err(std::io::Error::other("fixture rejects first delivery").into());
            }
            messages.truncate(self.store_max);
            Ok(messages)
        })
    }

    fn idle<'a>(&'a self, _channel: &'a str) -> AdapterCallForSink<'a, ()> {
        Box::pin(async {
            self.idle.notify_one();
            Ok(())
        })
    }
}

type AdapterCallForSink<'a, T> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<T, SinkError>> + Send + 'a>>;

fn sink(email: Arc<EmailAdapter>, peer: Arc<Peer>, store_max: usize) -> Sink {
    Sink {
        email,
        peer,
        calls: Mutex::new(Vec::new()),
        ready: Notify::new(),
        idle: Notify::new(),
        fail_first: false,
        store_max,
        download: None,
    }
}

async fn notified(notify: &Notify) {
    tokio::time::timeout(Duration::from_secs(3), notify.notified())
        .await
        .expect("polling sink callback");
}

async fn delivered_to(sink: &Sink) -> bool {
    tokio::time::timeout(Duration::from_secs(3), async {
        tokio::select! {
            () = sink.ready.notified() => true,
            () = sink.idle.notified() => false,
        }
    })
    .await
    .expect("polling cycle dispatch")
}

#[tokio::test]
async fn imap_password_and_lifecycle() {
    let peer = Peer::start(true, &[]).await;
    let email = adapter(1024);
    let settings = channel(&peer);
    let secrets = Secrets::default();
    email
        .connect_imap_test(
            &settings,
            &secrets,
            TestTransport::Verified(peer.roots.clone().expect("test root")),
            false,
        )
        .await
        .expect("verified TLS IMAP connect");
    assert_eq!(peer.tls_counts(), (1, 1));
    let commands = peer.commands();
    assert!(
        commands
            .iter()
            .any(|command| command.replace('"', "") == format!("LOGIN {ACCOUNT} {PASSWORD}")),
        "verified connection never sent the configured LOGIN"
    );
    assert_eq!(*secrets.0.lock().expect("lookups"), ["EMAIL_PASSWORD"]);
    email.disconnect().await.expect("disconnect");
    assert!(!email.supports_polling());
    assert!(!peer.commands().iter().any(|command| command == "CLOSE"));
}

#[tokio::test]
async fn imap_oauth_refresh_and_secret_refs() {
    let peer = Peer::start(false, &[]).await;
    let http = fake_http::FakeHttp::serve(vec![
        fake_http::Reply::json(&json!({"access_token":"initial-fixture", "expires_in":0})),
        fake_http::Reply::json(&json!({"access_token":"refreshed-fixture", "expires_in":120})),
    ]);
    let email = adapter(1024);
    let mut settings = channel(&peer);
    settings.config_json.extend([
        ("auth_method".into(), json!("oauth2")),
        ("oauth2_client_id".into(), json!("$secret:TEST_CLIENT_ID")),
        ("oauth2_client_secret".into(), json!("TEST_CLIENT_SECRET")),
        (
            "oauth2_refresh_token".into(),
            json!("$secret:TEST_REFRESH_TOKEN"),
        ),
        (
            "oauth2_token_url".into(),
            json!(format!("{}/token", http.root())),
        ),
    ]);
    let secrets = Secrets::default();
    email
        .connect_imap_test(&settings, &secrets, TestTransport::PlainLoopback, true)
        .await
        .expect("OAuth IMAP connect");
    assert!(poll(&email).await.is_empty());
    let commands = peer.commands();
    for token in ["initial-fixture", "refreshed-fixture"] {
        let sasl = STANDARD.encode(format!("user={ACCOUNT}\x01auth=Bearer {token}\x01\x01"));
        assert!(commands.iter().any(|command| command == &sasl));
    }
    assert_eq!(
        *secrets.0.lock().expect("credential lookups"),
        ["TEST_CLIENT_ID", "TEST_CLIENT_SECRET", "TEST_REFRESH_TOKEN"]
    );
    assert_eq!(http.finish().len(), 2);
}

#[tokio::test]
async fn imap_untrusted_certificate_sends_no_auth() {
    let peer = Peer::start(true, &[]).await;
    let email = adapter(1024);
    let error = email
        .connect(&channel(&peer), &Secrets::default())
        .await
        .expect_err("untrusted server");
    assert_eq!(
        peer.tls_counts(),
        (1, 0),
        "TLS should fail before a session exists"
    );
    assert!(peer.commands().is_empty());
    assert!(!error.to_string().contains(PASSWORD));
    assert!(matches!(error, AdapterError::Config(_)));
}

#[tokio::test]
async fn empty_poll_calls_idle() {
    let peer = Arc::new(Peer::start(false, &[]).await);
    let email = adapter(1024);
    connect(&email, &peer).await;
    let sink = Arc::new(sink(email.clone(), peer.clone(), 0));
    let manager = sink.clone().manager();
    assert!(manager.start_polling("fixture", email, None));
    notified(&sink.idle).await;
    manager.stop_all().await;
    assert!(sink.calls.lock().expect("calls").is_empty());
    assert!(
        peer.commands()
            .iter()
            .any(|command| command == "UID SEARCH UNSEEN")
    );
}

#[tokio::test]
async fn acknowledges_only_the_stored_subset() {
    let peer = Arc::new(Peer::start(false, &[(7, FIRST), (8, SECOND)]).await);
    let email = adapter(4096);
    connect(&email, &peer).await;
    let sink = Arc::new(sink(email.clone(), peer.clone(), 1));
    let manager = sink.clone().manager();
    assert!(manager.start_polling("fixture", email, None));
    assert!(
        delivered_to(&sink).await,
        "nonempty poll did not reach the storage sink"
    );
    peer.wait_for_seen(&[7]).await;
    manager.stop_all().await;
    assert_eq!(
        message_ids(&sink.calls.lock().expect("calls")[0]),
        ["first@example.test", "second@example.test"]
    );
    let commands = peer.commands();
    assert!(commands.iter().any(|command| command == "SELECT INBOX"));
    assert!(
        commands
            .iter()
            .any(|command| command.starts_with("UID FETCH 8 ") && command.contains("BODY.PEEK"))
    );
    assert!(
        commands
            .iter()
            .any(|command| command == "UID STORE 7 +FLAGS.SILENT (\\Seen)")
    );
}

#[tokio::test]
async fn sink_failure_retries_without_seen() {
    let peer = Arc::new(Peer::start(false, &[(7, FIRST)]).await);
    let email = adapter(1024);
    connect(&email, &peer).await;
    let mut failing_sink = sink(email.clone(), peer.clone(), 1);
    failing_sink.fail_first = true;
    let sink = Arc::new(failing_sink);
    let manager = sink.clone().manager();
    assert!(manager.start_polling("fixture", email, None));
    assert!(
        delivered_to(&sink).await,
        "first unread delivery did not reach the failing sink"
    );
    assert!(peer.seen().is_empty());
    peer.wait_for_seen(&[7]).await;
    manager.stop_all().await;
    let calls = sink.calls.lock().expect("retries");
    assert_eq!(calls.len(), 2);
    assert_eq!(message_ids(&calls[0]), message_ids(&calls[1]));
}

#[tokio::test]
async fn ack_failure_and_uidvalidity_change() {
    let peer = Peer::start(false, &[(7, FIRST)]).await;
    let email = adapter(1024);
    connect(&email, &peer).await;
    let first = [email.seed_imap_batch(1, false)];
    peer.fail_store(true);
    assert!(
        matches!(
            email.acknowledge(&first).await,
            Err(AdapterError::Platform(_))
        ),
        "provider STORE refusal did not surface at the acknowledgement boundary"
    );
    assert!(peer.seen().is_empty());
    let retry = poll(&email).await;
    assert_eq!(message_ids(&retry), message_ids(&first));
    peer.fail_store(false);
    peer.change_uidvalidity(42);
    let before = peer
        .commands()
        .iter()
        .filter(|command| command.starts_with("UID STORE"))
        .count();
    let _ = email.acknowledge(&retry).await;
    assert_eq!(
        peer.commands()
            .iter()
            .filter(|command| command.starts_with("UID STORE"))
            .count(),
        before
    );
    assert!(peer.seen().is_empty());
    email
        .acknowledge(&poll(&email).await)
        .await
        .expect("current UIDVALIDITY");
    assert_eq!(peer.seen(), [7]);
}

#[tokio::test]
async fn superseded_poll_cannot_acknowledge() {
    let peer = Peer::start(false, &[(7, FIRST)]).await;
    let email = adapter(1024);
    connect(&email, &peer).await;
    let first = [email.seed_imap_batch(1, false)];
    email.disconnect().await.expect("replace generation");
    connect(&email, &peer).await;
    let second = [email.seed_imap_batch(2, false)];
    assert_eq!(message_ids(&first), message_ids(&second));
    assert_eq!(
        first[0].metadata["imap_uidvalidity"],
        second[0].metadata["imap_uidvalidity"]
    );
    assert_eq!(
        first[0].metadata["imap_uid"],
        second[0].metadata["imap_uid"]
    );
    assert_ne!(
        first[0].metadata["imap_batch_id"],
        second[0].metadata["imap_batch_id"]
    );
    let _ = email.acknowledge(&first).await;
    assert!(
        peer.commands()
            .iter()
            .all(|command| !command.starts_with("UID STORE"))
    );
    let result = email.acknowledge(&second).await;
    assert_eq!(
        (result, peer.seen()),
        (Ok(()), vec![7]),
        "only the current batch can STORE"
    );
}

#[tokio::test]
async fn mime_body_charset_and_sender() {
    let plain = "Content-Type: text/plain; charset=iso-8859-1\r\nContent-Transfer-Encoding: quoted-printable\r\n\r\nCaf=E9 plain";
    let html = "Content-Type: text/html\r\n\r\n<b>HTML fallback</b>";
    let envelope = |one, two| {
        format!(
            "From: =?iso-8859-1?Q?Andr=E9?= <alice@example.test>\r\nSubject: =?iso-8859-1?Q?Caf=E9?=\r\nMIME-Version: 1.0\r\nContent-Type: multipart/alternative; boundary=fixture\r\n\r\n--fixture\r\n{one}\r\n--fixture\r\n{two}\r\n--fixture--\r\n"
        )
    };
    let a = envelope(plain, html);
    let b = envelope(html, plain);
    let peer = Peer::start(false, &[(7, a.as_bytes()), (8, b.as_bytes())]).await;
    let email = adapter(4096);
    connect(&email, &peer).await;
    let messages = poll(&email).await;
    assert_eq!(messages.len(), 2);
    for message in messages {
        assert_eq!(message.content.trim_end(), "Café plain");
        assert_eq!(message.content_type, "text/plain");
        assert_eq!(message.platform_destination, "alice@example.test");
        assert_eq!(message.metadata["subject"], "Café");
        assert_eq!(
            message.sender.expect("sender").display_name.as_deref(),
            Some("André")
        );
    }
}

#[tokio::test]
async fn message_ids_and_threading() {
    let reply = b"From: alice@example.test\r\nMessage-ID: <reply@example.test>\r\nIn-Reply-To: <parent@example.test>\r\nReferences: <elsewhere@example.test>\r\n\r\nreply\r\n";
    let fallback = b"From: bob@example.test\r\nReferences: <root@example.test> <last@example.test>\r\n\r\nreply\r\n";
    let peer = Peer::start(false, &[(7, reply), (8, fallback), (9, SECOND)]).await;
    let email = adapter(4096);
    connect(&email, &peer).await;
    let messages = poll(&email).await;
    assert_eq!(
        message_ids(&messages),
        ["reply@example.test", "imap:41:8", "second@example.test"]
    );
    assert_eq!(
        messages[0].platform_thread_id.as_deref(),
        Some("<parent@example.test>")
    );
    assert_eq!(
        messages[1].platform_thread_id.as_deref(),
        Some("<last@example.test>")
    );
    assert!(messages[2].platform_thread_id.is_none());
}

#[tokio::test]
async fn attachment_bytes_reach_the_fake_sink() {
    let peer = Arc::new(Peer::start(false, &[(7, ATTACHMENT)]).await);
    let email = adapter(1024);
    connect(&email, &peer).await;
    let temp = tempfile::tempdir().expect("temp dir");
    let path = temp.path().join("sink-owned");
    let mut sink_with_file = sink(email.clone(), peer.clone(), 1);
    sink_with_file.download = Some(path.clone());
    let sink = Arc::new(sink_with_file);
    let manager = sink.clone().manager();
    assert!(manager.start_polling("fixture", email, None));
    assert!(
        delivered_to(&sink).await,
        "the attachment never reached the sink"
    );
    peer.wait_for_seen(&[7]).await;
    manager.stop_all().await;
    assert_eq!(std::fs::read(path).expect("stored attachment"), b"abc");
    let calls = sink.calls.lock().expect("sink observations");
    assert_eq!(
        calls[0][0].attachments[0].filename.as_deref(),
        Some("notes.txt")
    );
}

#[tokio::test]
async fn attachment_overflow_and_stale_handles() {
    let peer = Peer::start(false, &[(7, ATTACHMENT)]).await;
    let email = adapter(1024);
    connect(&email, &peer).await;
    let first = [email.seed_imap_batch(1, true)];
    let second = [email.seed_imap_batch(2, true)];
    let old = &first[0].attachments[0];
    let current = &second[0].attachments[0];
    assert_eq!(
        first[0].metadata["imap_uid"],
        second[0].metadata["imap_uid"]
    );
    assert_eq!(
        first[0].metadata["imap_uidvalidity"],
        second[0].metadata["imap_uidvalidity"]
    );
    assert_ne!(old.platform_file_id, current.platform_file_id);
    let temp = tempfile::tempdir().expect("temp dir");
    let path = temp.path().join("received");
    assert!(email.fetch_attachment(old, &path, 3).await.is_err());
    assert!(!path.exists());
    assert!(email.fetch_attachment(current, &path, 2).await.is_err());
    assert!(!path.exists());
    assert!(
        email.fetch_attachment(current, &path, 3).await.is_ok(),
        "the current locator must work after stale and oversized attempts"
    );
    assert!(email.fetch_attachment(current, &path, 3).await.is_err());
    assert_eq!(std::fs::read(path).expect("preserved bytes"), b"abc");
}

#[tokio::test]
async fn literal_guard_admits_only_bounded_framing() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let (mut sender, reader) = tokio::io::duplex(32);
    let framed = b"* BODY[] {5+}\r\n{1}\r\n)\r\n";
    let send = tokio::spawn(async move {
        for fragment in framed.chunks(2) {
            sender.write_all(fragment).await.expect("fixture write");
            tokio::task::yield_now().await;
        }
    });
    let mut guarded = imap_wire::guard(reader, 5);
    let mut bytes = Vec::new();
    guarded
        .read_to_end(&mut bytes)
        .await
        .expect("bounded frame");
    send.await.expect("fixture task");
    assert_eq!(bytes, framed);
    for line in [&b"* BODY[] {6}\r\n"[..], &b"* BODY[] {x}\r\n"[..]] {
        let mut reads = Vec::new();
        let reader = super::test_imap::TrackingReader::new(line, b"sample", &mut reads);
        let mut withheld = Vec::new();
        let error = imap_wire::guard(reader, 5)
            .read_to_end(&mut withheld)
            .await
            .expect_err("reject invalid or over-limit declaration");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        assert!(withheld.is_empty());
        assert!(!reads.is_empty(), "the guard read the protocol line");
        assert!(
            reads.iter().all(|(offset, _)| *offset < line.len()),
            "the guard requested the body after the rejected line: {reads:?}"
        );
    }
}

#[tokio::test]
async fn bounded_fetch_keeps_other_mail_eligible() {
    let mut diagnostics = RejectionDiagnostics::new();
    for uid in 1..=256 {
        assert!(diagnostics.record(41, uid), "first rejection for UID {uid}");
        assert!(
            !diagnostics.record(41, uid),
            "repeat rejection for UID {uid}"
        );
    }
    for uid in 257..=272 {
        assert!(!diagnostics.record(41, uid), "at capacity");
        assert_eq!(diagnostics.retained(), 256);
    }
    assert!(
        diagnostics.record(42, 1),
        "new UIDVALIDITY can emit diagnostics"
    );
    assert_eq!(diagnostics.retained(), 1);

    let oversized = [b'X'; 600];
    let malformed =
        b"From: Alice <alice@example.test>, Bob <bob@example.test>\r\n\r\nambiguous sender\r\n";
    let peer = Peer::start(false, &[(6, malformed), (7, &oversized), (8, SECOND)]).await;
    let email = adapter(256);
    connect(&email, &peer).await;
    assert!(
        poll(&email).await.is_empty(),
        "first poll exhausts its wire budget"
    );
    let commands = peer.commands();
    let expected = format!(
        "UID FETCH 7 (UID RFC822.SIZE BODY.PEEK[]<0.{}>)",
        256 - malformed.len()
    );
    assert!(
        commands.iter().any(|command| command == &expected),
        "the malformed message consumed its wire bytes: {commands:?}"
    );
    assert!(
        commands
            .iter()
            .all(|command| !command.starts_with("UID FETCH 8 "))
    );
    assert!(peer.seen().is_empty());
    let messages = poll(&email).await;
    assert_eq!(message_ids(&messages), ["second@example.test"]);
    assert!(
        peer.commands()[commands.len()..]
            .iter()
            .any(|command| command.starts_with("UID FETCH 8 ")),
        "a fresh poll rotates to the deferred UID"
    );
    email
        .acknowledge(&messages)
        .await
        .expect("only admitted mail");
    assert_eq!(peer.seen(), [8]);
}

#[tokio::test]
async fn polling_is_configured_and_webhooks_stay_unsupported() {
    let peer = Peer::start(false, &[]).await;
    let email = adapter(1024);
    assert!(!email.supports_polling());
    connect(&email, &peer).await;
    assert!(email.supports_polling());
    assert!(!email.supports_webhooks());
    assert!(matches!(
        email
            .inbound(InboundDelivery::Pushed {
                payload: b"{}",
                headers: &[]
            })
            .await,
        Err(AdapterError::Unsupported)
    ));
    email.disconnect().await.expect("disconnect");
    assert!(!email.supports_polling());
}
