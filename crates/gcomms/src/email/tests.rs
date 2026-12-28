#[path = "../../tests/common/fake_http.rs"]
pub(super) mod fake_http;

use std::collections::BTreeMap;
use std::future::{Future, poll_fn};
use std::sync::{Arc, Mutex};
use std::task::Poll;

use base64::{Engine, engine::general_purpose::STANDARD};
use fake_http::{FakeHttp, Reply};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::test_smtp::{FakeSmtp, Scenario, Session};
use super::*;
use crate::attachment_send::ATTACHMENT_CAP_KEY;

const PYTHON: &str = include_str!("../../tests/fixtures/email_outbound.json");
const SENDER: &str = "bot@example.test";
const PASSWORD: &str = "fixture-password";
const PROVIDER_TEXT: &str = "raw-fixture-provider-text";

#[derive(Default)]
struct Secrets {
    looked_up: Mutex<Vec<String>>,
}

impl SecretLookup for Secrets {
    fn resolve(&self, name: &str) -> Option<String> {
        self.looked_up
            .lock()
            .expect("lookup log")
            .push(name.to_owned());
        match name {
            "EMAIL_PASSWORD" | "TEST_PASSWORD" => Some(PASSWORD.to_owned()),
            "TEST_CLIENT_ID" | "TEST_REFRESH_TOKEN" => Some(format!("value-{name}")),
            "TEST_CLIENT_SECRET" => Some("value-TEST_CLIENT_SECRET\t".to_owned()),
            "$secret:ONCE" => Some(PASSWORD.to_owned()),
            "EMPTY_CREDENTIAL" => Some(String::new()),
            "BLANK_CREDENTIAL" => Some(" \t ".to_owned()),
            _ => None,
        }
    }
}

impl Secrets {
    fn take(&self) -> Vec<String> {
        std::mem::take(&mut *self.looked_up.lock().expect("lookup log"))
    }
}

fn adapter(cap: u64) -> EmailAdapter {
    let mut active_values = Map::new();
    active_values.insert(ATTACHMENT_CAP_KEY.to_owned(), json!(cap));
    let (_, receiver) = watch::channel(ConfigEpoch {
        revision: 1,
        active_values: Arc::new(active_values),
    });
    EmailAdapter::new(receiver)
}

fn channel(smtp: &FakeSmtp) -> ChannelConfig {
    ChannelConfig {
        id: Uuid::nil(),
        channel_type: "email".to_owned(),
        name: "fixture".to_owned(),
        enabled: true,
        config_json: json!({
            "smtp_host": "127.0.0.1",
            "smtp_port": smtp.port(),
            "from_address": SENDER,
            "default_recipient": "default@example.test",
            "to_address": "legacy-config@example.test",
            "allow_plaintext_credentials": true,
        })
        .as_object()
        .expect("channel object")
        .clone(),
        webhook_secret: None,
    }
}

fn oauth_channel(smtp: &FakeSmtp, http: &FakeHttp) -> ChannelConfig {
    let mut channel = channel(smtp);
    channel.config_json.extend([
        ("auth_method".to_owned(), json!("oauth2")),
        (
            "oauth2_client_id".to_owned(),
            json!("$secret:TEST_CLIENT_ID"),
        ),
        (
            "oauth2_client_secret".to_owned(),
            json!("TEST_CLIENT_SECRET"),
        ),
        (
            "oauth2_refresh_token".to_owned(),
            json!("$secret:TEST_REFRESH_TOKEN"),
        ),
        (
            "oauth2_token_url".to_owned(),
            json!(format!("{}/token", http.root())),
        ),
    ]);
    channel
}

fn message(body: &str) -> OutboundMessage {
    OutboundMessage {
        platform_destination: String::new(),
        content: body.to_owned(),
        content_type: "text".to_owned(),
        platform_thread_id: None,
        id: None,
        session_id: None,
        metadata: Map::new(),
    }
}

fn fixture(section: &str, name: &str) -> Value {
    let capture: Value = serde_json::from_str(PYTHON).expect("Python capture JSON");
    capture[section][name].clone()
}

fn token_reply(token: &str, expires_in: Option<u64>) -> Reply {
    let mut data = json!({"access_token": token});
    if let Some(expires_in) = expires_in {
        data["expires_in"] = json!(expires_in);
    }
    Reply::json(&data)
}

fn auth_payload(session: &Session, mechanism: &str) -> Vec<u8> {
    let prefix = format!("AUTH {mechanism} ");
    let encoded = session
        .commands
        .iter()
        .find_map(|command| command.strip_prefix(&prefix))
        .expect("expected SMTP authentication mechanism");
    STANDARD.decode(encoded).expect("synthetic SASL frame")
}

fn header_map(head: &str) -> BTreeMap<String, String> {
    let mut headers = BTreeMap::new();
    let mut last = String::new();
    for line in head.lines() {
        if line.starts_with([' ', '\t']) {
            let value: &mut String = headers.get_mut(&last).expect("folded header follows field");
            value.push(' ');
            value.push_str(line.trim());
        } else {
            let (name, value) = line.split_once(':').expect("MIME header");
            last = name.to_ascii_lowercase();
            headers.insert(last.clone(), value.trim().to_owned());
        }
    }
    headers
}

fn mime_text(body: &str, encoding: Option<&String>) -> Vec<u8> {
    match encoding.map(String::as_str) {
        Some("base64") => STANDARD
            .decode(body.lines().collect::<String>())
            .expect("base64 MIME part"),
        Some("quoted-printable") => {
            let mut decoded = Vec::new();
            let mut bytes = body.bytes();
            while let Some(byte) = bytes.next() {
                if byte != b'=' {
                    decoded.push(byte);
                    continue;
                }
                let first = bytes.next().expect("quoted-printable continuation");
                if first == b'\n' {
                    continue;
                }
                let second = bytes.next().expect("quoted-printable encoding pair");
                let high = char::from(first)
                    .to_digit(16)
                    .expect("quoted-printable first hex digit");
                let low = char::from(second)
                    .to_digit(16)
                    .expect("quoted-printable second hex digit");
                decoded.push(u8::try_from((high << 4) | low).expect("decoded byte"));
            }
            decoded
        }
        _ => body.as_bytes().to_vec(),
    }
}

fn assert_mime(raw: &str, expected: &Value) {
    let (head, body) = raw.split_once("\n\n").expect("MIME header and body");
    let headers = header_map(head);
    let content_type = headers.get("content-type").expect("MIME content type");
    let kind = content_type.split(';').next().expect("media type");
    assert_eq!(kind, expected["mime"].as_str().expect("oracle media type"));
    if let Some(parts) = expected["parts"].as_array() {
        let boundary = content_type
            .split(';')
            .find_map(|value| value.trim().strip_prefix("boundary="))
            .expect("multipart boundary")
            .trim_matches('"');
        let marker = format!("--{boundary}");
        let mut actual = body.split(&marker).skip(1);
        for part in parts {
            let bytes = actual.next().expect("expected multipart child");
            assert_mime(bytes.strip_prefix('\n').expect("part after boundary"), part);
        }
        assert!(actual.next().expect("closing boundary").starts_with("--"));
        assert!(actual.next().is_none(), "unexpected MIME child");
    } else if let Some(filename) = expected["filename"].as_str() {
        let disposition = headers
            .get("content-disposition")
            .expect("attachment disposition");
        assert!(disposition.starts_with("attachment;"));
        let actual = disposition
            .split(';')
            .find_map(|value| value.trim().strip_prefix("filename="))
            .expect("attachment filename")
            .trim_matches('"');
        assert_eq!(actual, filename);
        assert_eq!(
            STANDARD.encode(mime_text(body, headers.get("content-transfer-encoding"))),
            expected["bytes_base64"]
                .as_str()
                .expect("oracle attachment bytes"),
        );
    } else {
        let text = String::from_utf8(mime_text(body, headers.get("content-transfer-encoding")))
            .expect("UTF-8 test MIME text");
        assert_eq!(
            text.trim_end_matches('\n'),
            expected["text"].as_str().expect("oracle text")
        );
    }
}

fn assert_projection(session: &Session, id: &str, name: &str) {
    let expected = fixture("outbound", name);
    let data = String::from_utf8(session.data.clone().expect("SMTP DATA was sent"))
        .expect("UTF-8 fixture DATA")
        .replace("\r\n", "\n");
    let (head, _) = data.split_once("\n\n").expect("message head");
    let headers = header_map(head);
    for (name, value) in expected["headers"].as_object().expect("oracle headers") {
        assert_eq!(
            headers.get(&name.to_ascii_lowercase()).map(String::as_str),
            value.as_str()
        );
    }
    assert_eq!(headers.get("message-id").map(String::as_str), Some(id));
    let (_, domain) = id.rsplit_once('@').expect("message ID domain");
    assert_eq!(
        domain.strip_suffix('>'),
        expected["message_id_domain"].as_str()
    );
    assert!(id.starts_with('<'));
    let from = format!(
        "MAIL FROM:<{}>",
        expected["envelope"]["from"].as_str().expect("oracle From")
    );
    assert!(
        session
            .commands
            .iter()
            .any(|command| command.starts_with(&from))
    );
    let recipients = session
        .commands
        .iter()
        .filter_map(|command| command.strip_prefix("RCPT TO:<"))
        .map(|recipient| recipient.split_once('>').expect("SMTP recipient").0)
        .collect::<Vec<_>>();
    assert_eq!(
        recipients,
        expected["envelope"]["to"]
            .as_array()
            .expect("oracle recipients")
            .iter()
            .map(|recipient| recipient.as_str().expect("oracle recipient"))
            .collect::<Vec<_>>()
    );
    assert_mime(&data, &expected["mime"]);
}

fn assert_redacted(error: &AdapterError) {
    for text in [error.to_string(), format!("{error:?}")] {
        for sensitive in [
            PASSWORD,
            PROVIDER_TEXT,
            "TEST_CLIENT_SECRET",
            "TEST_REFRESH_TOKEN",
        ] {
            assert!(!text.contains(sensitive));
        }
    }
}

#[tokio::test]
async fn password_connect_disconnect() {
    let smtp = FakeSmtp::serve([Scenario::Accept, Scenario::Accept]);
    let email = adapter(64);
    let secrets = Secrets::default();
    email
        .connect(&channel(&smtp), &secrets)
        .await
        .expect("password probe");
    assert_eq!(secrets.take(), ["EMAIL_PASSWORD"]);
    let id = email
        .outbound(&message("Hello"))
        .await
        .expect("password send");
    assert!(id.is_some());
    email.disconnect().await.expect("disconnect");
    email.disconnect().await.expect("idempotent disconnect");
    assert!(email.outbound(&message("offline")).await.is_err());
    let sessions = smtp.finish();
    assert_eq!(sessions.len(), 2);
    assert!(sessions[0].commands.iter().any(|command| command == "NOOP"));
    assert!(sessions[0].data.is_none());
    assert_eq!(
        auth_payload(&sessions[0], "PLAIN"),
        format!("\0{SENDER}\0{PASSWORD}").into_bytes()
    );
    assert_eq!(
        auth_payload(&sessions[1], "PLAIN"),
        format!("\0{SENDER}\0{PASSWORD}").into_bytes()
    );
    assert!(sessions[1].data.is_some());
}

#[tokio::test]
async fn secret_refs_fail_before_io() {
    let smtp = FakeSmtp::serve([Scenario::Accept]);
    let http = FakeHttp::serve(vec![token_reply("fixture-unused", None)]);
    let email = adapter(64);
    let secrets = Secrets::default();
    let mut config = channel(&smtp);
    config
        .config_json
        .insert("password".to_owned(), json!("$secret:$secret:ONCE"));
    email
        .connect(&config, &secrets)
        .await
        .expect("one secret prefix stripped");
    assert_eq!(secrets.take(), ["$secret:ONCE"]);
    for name in [
        "",
        "$secret:",
        "   ",
        "literal-looking-unresolved",
        "EMPTY_CREDENTIAL",
        "BLANK_CREDENTIAL",
    ] {
        config
            .config_json
            .insert("password".to_owned(), json!(name));
        let error = email
            .connect(&config, &secrets)
            .await
            .expect_err("bad reference refused");
        assert!(matches!(error, AdapterError::Config(_)));
        assert_redacted(&error);
    }
    assert_eq!(
        secrets.take(),
        [
            "literal-looking-unresolved",
            "EMPTY_CREDENTIAL",
            "BLANK_CREDENTIAL"
        ]
    );
    for key in [
        "oauth2_client_id",
        "oauth2_client_secret",
        "oauth2_refresh_token",
    ] {
        for name in ["UNRESOLVED", "EMPTY_CREDENTIAL", "BLANK_CREDENTIAL"] {
            let mut config = oauth_channel(&smtp, &http);
            config.config_json.insert(key.to_owned(), json!(name));
            let error = email
                .connect_loopback_oauth(&config, &secrets)
                .await
                .expect_err("required OAuth lookup");
            assert!(matches!(error, AdapterError::Config(_)));
            assert_redacted(&error);
        }
    }
    assert!(http.finish().is_empty());
    assert_eq!(smtp.finish().len(), 1);
}

#[tokio::test]
async fn smtp_tls_policy() {
    let smtp = FakeSmtp::serve([Scenario::NoStartTls]);
    let email = adapter(64);
    let secrets = Secrets::default();
    let mut config = channel(&smtp);
    for opt_in in [json!(false), json!("true"), json!(1)] {
        config
            .config_json
            .insert("allow_plaintext_credentials".to_owned(), opt_in);
        assert!(matches!(
            email.connect(&config, &secrets).await,
            Err(AdapterError::Config(_))
        ));
    }
    config
        .config_json
        .insert("smtp_port".to_owned(), json!(587));
    let error = email
        .probe_on_test_port(&config, &secrets, smtp.port())
        .await
        .expect_err("mandatory STARTTLS");
    assert!(!matches!(error, AdapterError::Unsupported));
    assert_eq!(test_smtp_mode(465), Some("implicit-tls"));
    assert_eq!(test_smtp_mode(587), Some("starttls"));
    let sessions = smtp.finish();
    assert_eq!(sessions.len(), 1);
    assert!(
        sessions[0]
            .commands
            .iter()
            .any(|line| line.starts_with("EHLO"))
    );
    assert!(
        sessions[0]
            .commands
            .iter()
            .all(|line| !line.starts_with("AUTH"))
    );
}

#[tokio::test]
async fn smtp_refused_starttls_sends_no_auth_and_does_not_reconnect() {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let peer = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut stream = BufReader::new(stream);
        stream
            .get_mut()
            .write_all(b"220 fixture ESMTP\r\n")
            .await
            .unwrap();
        let mut command = String::new();
        stream.read_line(&mut command).await.unwrap();
        assert!(command.starts_with("EHLO "));
        stream
            .get_mut()
            .write_all(b"250-fixture\r\n250-STARTTLS\r\n250 AUTH PLAIN\r\n")
            .await
            .unwrap();
        command.clear();
        stream.read_line(&mut command).await.unwrap();
        assert_eq!(command, "STARTTLS\r\n");
        stream
            .get_mut()
            .write_all(b"454 TLS unavailable\r\n")
            .await
            .unwrap();
        command.clear();
        if stream.read_line(&mut command).await.unwrap() != 0 {
            assert!(
                command == "QUIT\r\n",
                "only QUIT is allowed after a refused upgrade"
            );
            stream.get_mut().write_all(b"221 bye\r\n").await.unwrap();
        }
        let mut after_refusal = Vec::new();
        stream.read_to_end(&mut after_refusal).await.unwrap();
        assert!(
            after_refusal.is_empty(),
            "client must close before sending credentials"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(50), listener.accept())
                .await
                .is_err()
        );
    });
    let unused_smtp = FakeSmtp::serve([]);
    let mut config = channel(&unused_smtp);
    config.config_json.insert("smtp_port".into(), json!(587));
    let error = adapter(64)
        .probe_on_test_port(&config, &Secrets::default(), port)
        .await
        .expect_err("a refused upgrade cannot fall back to plaintext");
    tokio::time::timeout(Duration::from_secs(5), peer)
        .await
        .unwrap()
        .unwrap();
    assert_redacted(&error);
    assert!(unused_smtp.finish().is_empty());
}

#[tokio::test]
async fn plain_envelope_and_destination_precedence() {
    let smtp = FakeSmtp::serve([]);
    let http = FakeHttp::serve(vec![
        token_reply("fixture-first", None),
        token_reply("unexpected-refresh", None),
    ]);
    let email = adapter(64);
    email
        .connect_loopback_oauth(&oauth_channel(&smtp, &http), &Secrets::default())
        .await
        .expect("OAuth and SMTP probe");
    let mut plain = message("Hello\n.second line");
    plain.platform_destination = "primary@example.test, second@example.test".to_owned();
    plain
        .metadata
        .insert("to_address".to_owned(), json!("ignored@example.test"));
    let plain_id = email
        .outbound(&plain)
        .await
        .expect("plain send")
        .expect("message ID");
    let mut legacy = message("Legacy");
    legacy
        .metadata
        .insert("to_address".to_owned(), json!("legacy@example.test"));
    let legacy_id = email
        .outbound(&legacy)
        .await
        .expect("legacy send")
        .expect("message ID");
    let default_id = email
        .outbound(&message("Default"))
        .await
        .expect("default send")
        .expect("message ID");
    let mut recipients = message("recipient boundary");
    recipients.platform_destination = (0..100)
        .map(|n| format!("a{n}@b.co"))
        .collect::<Vec<_>>()
        .join(",");
    assert!(
        email
            .outbound(&recipients)
            .await
            .expect("100 recipients")
            .is_some()
    );
    email.expire_test_token().await;
    recipients.platform_destination.push_str(",extra@b.co");
    assert!(recipients.platform_destination.len() <= 998);
    assert!(email.outbound(&recipients).await.is_err());
    assert_eq!(http.finish().len(), 1);
    let sessions = smtp.finish();
    assert_eq!(sessions.len(), 5);
    assert_projection(&sessions[1], &plain_id, "plain");
    assert_projection(&sessions[2], &legacy_id, "legacy_recipient");
    assert_projection(&sessions[3], &default_id, "default_recipient");
    assert_eq!(
        sessions[4]
            .commands
            .iter()
            .filter(|line| line.starts_with("RCPT TO:"))
            .count(),
        100
    );
}

#[tokio::test]
async fn html_alternative_and_threading() {
    let smtp = FakeSmtp::serve([]);
    let email = adapter(64);
    email
        .connect(&channel(&smtp), &Secrets::default())
        .await
        .expect("SMTP probe");
    let mut html = message("<p>Hello &amp; <a href='https://example.test/'>link</a><br>next</p>");
    html.content_type = "html".to_owned();
    html.platform_thread_id = Some("<thread@example.test>".to_owned());
    html.metadata
        .insert("subject".to_owned(), json!("Re: Example"));
    let reply_id = email
        .outbound(&html)
        .await
        .expect("HTML reply")
        .expect("message ID");
    html.content = "<b>html</b>".to_owned();
    html.metadata.clear();
    html.platform_thread_id = Some("thread-123".to_owned());
    let bare_id = email
        .outbound(&html)
        .await
        .expect("bare thread reply")
        .expect("message ID");
    let sessions = smtp.finish();
    assert_eq!(sessions.len(), 3);
    assert_projection(&sessions[1], &reply_id, "html_reply");
    assert_projection(&sessions[2], &bare_id, "html_bare_thread");
}

#[tokio::test]
async fn invalid_headers_never_submit() {
    let smtp = FakeSmtp::serve([]);
    let http = FakeHttp::serve(vec![
        token_reply("fixture-first", None),
        token_reply("unexpected-refresh", None),
    ]);
    let email = adapter(64);
    email
        .connect_loopback_oauth(&oauth_channel(&smtp, &http), &Secrets::default())
        .await
        .expect("OAuth and SMTP probe");
    let mut at_limit = message(&"🙂".repeat(100_000));
    at_limit
        .metadata
        .insert("subject".to_owned(), json!("é".repeat(499)));
    assert!(
        email
            .outbound(&at_limit)
            .await
            .expect("body and header at limit")
            .is_some()
    );
    email.expire_test_token().await;
    let mut oversized_body = at_limit.clone();
    oversized_body.content.push('🙂');
    let excess_scalars = message(&"x".repeat(100_001));
    let mut oversized_header = at_limit.clone();
    oversized_header
        .metadata
        .insert("subject".to_owned(), json!(format!("{}x", "é".repeat(499))));
    let mut unsafe_subject = message("text");
    unsafe_subject
        .metadata
        .insert("subject".to_owned(), json!("two\nlines"));
    let mut nonstring_subject = message("text");
    nonstring_subject
        .metadata
        .insert("subject".to_owned(), json!(123));
    let mut unsafe_thread = message("text");
    unsafe_thread.platform_thread_id = Some("two\r\nlines".to_owned());
    let mut unsafe_recipient = message("text");
    unsafe_recipient.platform_destination = "two\r\nlines".to_owned();
    for input in [
        oversized_body,
        excess_scalars,
        oversized_header,
        unsafe_subject,
        nonstring_subject,
        unsafe_thread,
        unsafe_recipient,
    ] {
        let error = email
            .outbound(&input)
            .await
            .expect_err("invalid input at adapter entry");
        assert!(matches!(error, AdapterError::Config(_)));
    }
    assert_eq!(http.finish().len(), 1);
    assert_eq!(smtp.finish().len(), 2);
}

#[tokio::test]
async fn attachment_mime_and_missing_file() {
    let smtp = FakeSmtp::serve([]);
    let http = FakeHttp::serve(vec![
        token_reply("fixture-first", None),
        token_reply("unexpected-refresh", None),
    ]);
    let email = adapter(6);
    email
        .connect_loopback_oauth(&oauth_channel(&smtp, &http), &Secrets::default())
        .await
        .expect("OAuth and SMTP probe");
    let at_cap: &[u8] = b"em1\x00\xff\n";
    let mut outgoing = message("Body stays plain");
    outgoing.content_type = "html".to_owned();
    outgoing.platform_thread_id = Some("<thread@example.test>".to_owned());
    let mut attachment = OutboundAttachment {
        filename: "note.bin".to_owned(),
        content_type: String::new(),
        platform_url: Some("https://ignored.example.test/wrong-file".to_owned()),
    };
    let mut captured = Vec::new();
    for (name, content_type) in [
        ("attachment", "application/octet-stream"),
        ("attachment_default_type", ""),
        ("attachment_bare_major", "application"),
    ] {
        attachment.content_type = content_type.to_owned();
        let id = email
            .send_attachment(&outgoing, &attachment, at_cap)
            .await
            .expect("attachment at installed cap")
            .expect("message ID");
        captured.push((name, id));
    }
    email.expire_test_token().await;
    assert!(
        email
            .send_attachment(&outgoing, &attachment, b"em1\x00\xff\nX")
            .await
            .is_err()
    );
    assert_eq!(http.finish().len(), 1);
    let sessions = smtp.finish();
    assert_eq!(sessions.len(), 4);
    for (session, (name, id)) in sessions[1..].iter().zip(captured) {
        assert_projection(session, &id, name);
        // EM1 (L8): the attachment part carries exactly the slice passed in.
        let data = String::from_utf8(session.data.clone().expect("SMTP DATA was sent"))
            .expect("UTF-8 fixture DATA");
        assert!(data.contains(&STANDARD.encode(at_cap)), "{name}");
    }
}

#[tokio::test]
async fn oauth_form_and_xoauth2() {
    let smtp = FakeSmtp::serve([]);
    let http = FakeHttp::serve(vec![
        token_reply("fixture-token-one", None),
        token_reply("unexpected-refresh", None),
    ]);
    let email = adapter(64);
    let secrets = Secrets::default();
    email
        .connect_loopback_oauth(&oauth_channel(&smtp, &http), &secrets)
        .await
        .expect("OAuth and SMTP probe");
    assert_eq!(
        secrets.take(),
        ["TEST_CLIENT_ID", "TEST_CLIENT_SECRET", "TEST_REFRESH_TOKEN"]
    );
    assert!(
        email
            .outbound(&message("OAuth send"))
            .await
            .expect("cached token send")
            .is_some()
    );
    let requests = http.finish();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "POST");
    assert_eq!(requests[0].path, "/token");
    assert_eq!(
        requests[0].header("content-type"),
        Some("application/x-www-form-urlencoded")
    );
    let form = form_urlencoded::parse(&requests[0].body)
        .into_owned()
        .collect::<BTreeMap<_, _>>();
    assert_eq!(
        serde_json::to_value(form.keys().collect::<Vec<_>>()).expect("form keys"),
        fixture("oauth", "form_keys")
    );
    assert_eq!(form["grant_type"], "refresh_token");
    assert_eq!(form["client_id"], "value-TEST_CLIENT_ID");
    assert_eq!(form["client_secret"], "value-TEST_CLIENT_SECRET\t");
    assert_eq!(form["refresh_token"], "value-TEST_REFRESH_TOKEN");
    let sessions = smtp.finish();
    assert_eq!(sessions.len(), 2);
    for session in sessions {
        assert_eq!(
            auth_payload(&session, "XOAUTH2"),
            b"user=bot@example.test\x01auth=Bearer fixture-token-one\x01\x01"
        );
    }
}

#[tokio::test]
async fn oauth_expiry_and_single_refresh() {
    let smtp = FakeSmtp::serve([]);
    let http = FakeHttp::serve(vec![
        token_reply("fixture-original", None),
        token_reply("fixture-fresh", Some(120)),
        token_reply("unexpected-refresh", None),
    ]);
    let email = adapter(64);
    email
        .connect_loopback_oauth(&oauth_channel(&smtp, &http), &Secrets::default())
        .await
        .expect("initial refresh");
    let initial_ttl = email.remaining_test_token_seconds().await;
    assert_eq!(
        initial_ttl,
        fixture("oauth", "initial_expiry_delta_seconds")
            .as_u64()
            .expect("oracle default TTL")
    );
    email.expire_test_token().await;
    let first = message("one");
    let second = message("two");
    let (one, two) = tokio::join!(email.outbound(&first), email.outbound(&second));
    assert!(one.expect("first concurrent send").is_some());
    assert!(two.expect("second concurrent send").is_some());
    assert_eq!(
        email.remaining_test_token_seconds().await,
        fixture("oauth", "refreshed_expiry_delta_seconds")
            .as_u64()
            .expect("oracle supplied TTL")
    );
    assert_eq!(http.finish().len(), 2);
    let sessions = smtp.finish();
    assert_eq!(sessions.len(), 3);
    for session in &sessions[1..] {
        assert_eq!(
            auth_payload(session, "XOAUTH2"),
            b"user=bot@example.test\x01auth=Bearer fixture-fresh\x01\x01"
        );
    }
}

#[tokio::test]
async fn oauth_failures_are_redacted() {
    let smtp = FakeSmtp::serve([]);
    let success = json!({"access_token":"would-be-valid"}).to_string();
    let redirect = FakeHttp::serve(vec![token_reply("unexpected-redirect", None)]);
    let http = FakeHttp::serve(vec![
        Reply::Answer(201, vec![], success),
        Reply::Answer(302, vec![("location", redirect.root())], String::new()),
        Reply::Answer(
            401,
            vec![],
            format!("{PROVIDER_TEXT} value-TEST_CLIENT_SECRET"),
        ),
        Reply::json(&json!({"access_token":"", "expires_in":120})),
        Reply::json(&json!({"access_token":"valid", "expires_in":-1})),
    ]);
    let email = adapter(64);
    let secrets = Secrets::default();
    let config = oauth_channel(&smtp, &http);
    let error = email
        .connect(&config, &secrets)
        .await
        .expect_err("production rejects HTTP");
    assert!(matches!(error, AdapterError::Config(_)));
    for _ in 0..5 {
        let error = email
            .connect_loopback_oauth(&config, &secrets)
            .await
            .expect_err("invalid token response");
        assert!(!matches!(error, AdapterError::Unsupported));
        assert_redacted(&error);
    }
    assert_eq!(http.finish().len(), 5);
    assert!(redirect.finish().is_empty());
    assert!(smtp.finish().is_empty());
}

#[test]
fn loopback_token_address_must_be_loopback() {
    for address in ["192.0.2.1:443", "0.0.0.0:443", "[::]:443"] {
        let (_, receiver) = watch::channel(ConfigEpoch::unpublished());
        let refused =
            EmailAdapter::for_loopback(receiver, address.parse().expect("fixture address"));
        assert!(
            matches!(refused, Err(AdapterError::Config(_))),
            "{address} must be refused"
        );
    }
}

#[tokio::test]
async fn http_token_url_is_refused_by_both_constructors() {
    let smtp = FakeSmtp::serve([]);
    let http = FakeHttp::serve(vec![token_reply("unexpected-token", None)]);
    let config = oauth_channel(&smtp, &http);
    let token = http
        .root()
        .trim_start_matches("http://")
        .parse()
        .expect("loopback token address");
    let (_, receiver) = watch::channel(ConfigEpoch::unpublished());
    let loopback =
        EmailAdapter::for_loopback(receiver, token).expect("a loopback token address is accepted");
    for (name, email) in [("new", adapter(64)), ("for_loopback", loopback)] {
        let error = email
            .connect(&config, &Secrets::default())
            .await
            .expect_err("an http token URL must be refused");
        assert_eq!(
            error,
            AdapterError::Config("invalid email OAuth token endpoint".into()),
            "{name}"
        );
    }
    assert!(http.finish().is_empty(), "the token server was reached");
    assert!(smtp.finish().is_empty(), "the SMTP peer was reached");
}

#[tokio::test]
async fn smtp_failure_is_redacted_and_never_replays_data() {
    let smtp = FakeSmtp::serve([
        Scenario::Accept,
        Scenario::DropAfterData,
        Scenario::RefuseData,
        Scenario::RefuseFirstRecipient,
        Scenario::AcceptWithoutQuitReply,
    ]);
    let email = adapter(64);
    email
        .connect(&channel(&smtp), &Secrets::default())
        .await
        .expect("SMTP probe");
    for text in ["ambiguous delivery", "refused delivery"] {
        let error = email
            .outbound(&message(text))
            .await
            .expect_err("failed SMTP attempt");
        assert_redacted(&error);
    }
    let mut partial = message("independent send");
    partial.platform_destination = "first@example.test, accepted@example.test".to_owned();
    let partial_id = email
        .outbound(&partial)
        .await
        .expect("SMTP submission with one accepted recipient")
        .expect("message ID");
    let accepted_id = email
        .outbound(&message("accepted before QUIT"))
        .await
        .expect("accepted DATA survives a stalled QUIT")
        .expect("message ID");
    let sessions = smtp.finish();
    assert_eq!(sessions.len(), 5);
    let sent = sessions[1..]
        .iter()
        .map(|session| String::from_utf8_lossy(session.data.as_deref().expect("SMTP DATA")))
        .collect::<Vec<_>>();
    assert!(sent[0].contains("ambiguous delivery"));
    assert!(sent[1].contains("refused delivery"));
    assert!(sent[2].contains("independent send"));
    assert!(sent[2].contains(&partial_id));
    assert_eq!(
        sessions[3]
            .commands
            .iter()
            .filter(|command| command.starts_with("RCPT"))
            .count(),
        2
    );
    assert!(sent[3].contains("accepted before QUIT"));
    assert!(sent[3].contains(&accepted_id));
    assert_eq!(
        sessions[4]
            .commands
            .iter()
            .filter(|command| *command == "DATA")
            .count(),
        1
    );
    assert_eq!(
        sessions[4].commands.last().map(String::as_str),
        Some("QUIT")
    );
}

#[tokio::test]
async fn failed_or_superseded_connect_and_dormant_inbound() {
    let smtp = FakeSmtp::serve([Scenario::RefuseAuth, Scenario::Accept]);
    let http = FakeHttp::serve(vec![token_reply("fixture-first", None)]);
    let email = adapter(64);
    let secrets = Secrets::default();
    let password = channel(&smtp);
    let error = email
        .connect(&password, &secrets)
        .await
        .expect_err("rejected auth");
    assert!(matches!(error, AdapterError::Config(_)));
    assert_redacted(&error);
    assert!(email.outbound(&message("before connection")).await.is_err());
    let config = oauth_channel(&smtp, &http);
    let mut connect = Box::pin(email.connect_loopback_oauth(&config, &secrets));
    poll_fn(|context| {
        assert!(connect.as_mut().poll(context).is_pending());
        Poll::Ready(())
    })
    .await;
    email
        .disconnect()
        .await
        .expect("invalidate in-flight connect");
    assert!(connect.await.is_err());
    assert!(email.outbound(&message("stale state")).await.is_err());
    email.disconnect().await.expect("idempotent disconnect");
    assert!(!email.supports_webhooks());
    assert!(!email.supports_polling());
    assert!(matches!(
        email.acknowledge(&[]).await,
        Err(AdapterError::Unsupported)
    ));
    assert!(matches!(
        email.inbound(InboundDelivery::Poll).await,
        Err(AdapterError::Unsupported)
    ));
    assert_eq!(http.finish().len(), 1);
    assert_eq!(smtp.finish().len(), 1);
}

fn test_smtp_mode(port: u16) -> Option<&'static str> {
    match SmtpMode::configured("127.0.0.1", port, false).ok()? {
        SmtpMode::ImplicitTls(_) => Some("implicit-tls"),
        SmtpMode::StartTls(_) => Some("starttls"),
        SmtpMode::Plaintext => Some("plaintext"),
    }
}

impl EmailAdapter {
    async fn connect_loopback_oauth(
        &self,
        channel: &ChannelConfig,
        secrets: &dyn SecretLookup,
    ) -> Result<(), AdapterError> {
        self.connect_with(channel, secrets, EndpointPolicy::LoopbackHttp, None)
            .await
    }

    async fn probe_on_test_port(
        &self,
        channel: &ChannelConfig,
        secrets: &dyn SecretLookup,
        port: u16,
    ) -> Result<(), AdapterError> {
        assert_eq!(
            channel.config_json.get("smtp_host"),
            Some(&json!("127.0.0.1"))
        );
        self.connect_with(channel, secrets, EndpointPolicy::Https, Some(port))
            .await
    }

    async fn expire_test_token(&self) {
        let (_, connection) = self.connection().expect("connected test adapter");
        let Auth::OAuth(oauth) = &connection.auth else {
            panic!("test requires OAuth");
        };
        oauth.expire().await;
    }

    async fn remaining_test_token_seconds(&self) -> u64 {
        let (_, connection) = self.connection().expect("connected test adapter");
        let Auth::OAuth(oauth) = &connection.auth else {
            panic!("test requires OAuth");
        };
        oauth.seconds_remaining().await
    }
}
