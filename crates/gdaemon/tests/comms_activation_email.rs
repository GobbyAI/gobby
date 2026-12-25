//! Email admission through the native activation composition and an isolated secret store.

use std::io::Write;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use base64::{Engine, engine::general_purpose::STANDARD};
use gobby_comms::model::ChannelConfig;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

use super::comms_activation_providers::fixtures::{Rig, RigOptions, WAIT, channel};

const SENDER: &str = "mail-fixture@example.test";
const PASSWORD: &str = "synthetic-mail-fixture-value";
const EXPLICIT_PASSWORD: &str = "synthetic-mail-explicit-value";

fn email_channel(name: &str, port: u16) -> ChannelConfig {
    channel(
        name,
        "email",
        json!({
            "smtp_host": "127.0.0.1",
            "smtp_port": port,
            "from_address": SENDER,
            "allow_plaintext_credentials": true,
        }),
    )
}

#[tokio::test]
async fn email_credentials_are_store_only_on_activation() -> Result<()> {
    let rig = Rig::compose(RigOptions::default())?;
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let port = listener.local_addr()?.port();
    let raw_value = "synthetic-value-that-must-be-redacted";
    rig.seed_secret("EMAIL_PASSWORD", PASSWORD).await?;
    rig.seed_secret("A7_EMPTY_EMAIL_SECRET", "").await?;

    for (key, value, expected) in [
        ("password", raw_value, "must be store references"),
        ("oauth2_client_id", raw_value, "must be store references"),
        (
            "oauth2_client_secret",
            raw_value,
            "must be store references",
        ),
        (
            "oauth2_refresh_token",
            raw_value,
            "must be store references",
        ),
        (
            "password",
            "$secret:A7_MISSING_EMAIL_SECRET",
            "credential is missing",
        ),
        (
            "password",
            "$secret:A7_EMPTY_EMAIL_SECRET",
            "credential is empty",
        ),
        (
            "oauth2_client_id",
            "$secret:A7_MISSING_EMAIL_SECRET",
            "credential is missing",
        ),
        (
            "oauth2_client_secret",
            "$secret:A7_EMPTY_EMAIL_SECRET",
            "credential is empty",
        ),
        (
            "oauth2_refresh_token",
            "$secret:A7_MISSING_EMAIL_SECRET",
            "credential is missing",
        ),
    ] {
        let mut config = email_channel("mail-refused", port);
        config.config_json.insert(key.into(), Value::from(value));
        let error = rig
            .activation
            .runtime()
            .activate(&config)
            .await
            .expect_err("invalid credentials must be refused");
        let display = error.to_string();
        assert!(
            !display.contains(raw_value),
            "activation error exposed the supplied credential"
        );
        assert!(
            display.contains(expected),
            "{key} must fail at the credential admission boundary: {display}"
        );
    }
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(50), listener.accept())
            .await
            .is_err()
    );
    Ok(())
}

#[tokio::test]
async fn email_store_password_reaches_smtp_on_activation() -> Result<()> {
    let rig = Rig::compose(RigOptions::default())?;
    rig.seed_secret("EMAIL_PASSWORD", PASSWORD).await?;
    rig.seed_secret("A7_EXPLICIT_EMAIL_PASSWORD", EXPLICIT_PASSWORD)
        .await?;
    for (name, reference, password) in [
        ("mail-default", None, PASSWORD),
        (
            "mail-explicit",
            Some("$secret:A7_EXPLICIT_EMAIL_PASSWORD"),
            EXPLICIT_PASSWORD,
        ),
    ] {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let mut config = email_channel(name, listener.local_addr()?.port());
        if let Some(reference) = reference {
            config
                .config_json
                .insert("password".into(), Value::from(reference));
        }
        let peer = tokio::spawn(smtp_probe(listener, password, true));
        rig.activation.runtime().activate(&config).await?;
        assert!(
            tokio::time::timeout(WAIT, peer).await???,
            "the fake SMTP peer did not see the stored password in AUTH"
        );
    }
    Ok(())
}

#[tokio::test]
async fn email_default_password_must_resolve_on_activation() -> Result<()> {
    let rig = Rig::compose(RigOptions::default())?;
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let config = email_channel("mail-default-refused", listener.local_addr()?.port());

    for (stored, expected) in [
        (None, "credential is missing"),
        (Some(""), "credential is empty"),
    ] {
        if let Some(value) = stored {
            rig.seed_secret("EMAIL_PASSWORD", value).await?;
        }
        let error = rig
            .activation
            .runtime()
            .activate(&config)
            .await
            .expect_err("an unresolved default password must be refused");
        let display = error.to_string();
        assert!(
            display.contains(expected),
            "EMAIL_PASSWORD must fail at the credential admission boundary: {display}"
        );
    }
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(50), listener.accept())
            .await
            .is_err()
    );
    Ok(())
}

#[tokio::test]
async fn email_refused_login_exposes_no_password() -> Result<()> {
    let rig = Rig::compose(RigOptions::default())?;
    rig.seed_secret("EMAIL_PASSWORD", PASSWORD).await?;
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let config = email_channel("mail-login-refused", listener.local_addr()?.port());
    let peer = tokio::spawn(smtp_probe(listener, PASSWORD, false));

    let logs = Arc::new(Mutex::new(Vec::new()));
    let capture = logs.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_ansi(false)
        .with_writer(move || LogBuffer(capture.clone()))
        .finish();
    let guard = tracing::subscriber::set_default(subscriber);
    tracing::trace!("log capture is live");
    let error = rig
        .activation
        .runtime()
        .activate(&config)
        .await
        .expect_err("a refused login must fail activation");
    drop(guard);

    let display = error.to_string();
    assert!(
        display.contains("email SMTP operation failed"),
        "activation must fail at the refused login: {display}"
    );
    assert!(
        tokio::time::timeout(WAIT, peer).await???,
        "the fake SMTP peer did not see the stored password in AUTH"
    );
    let logs = String::from_utf8(logs.lock().unwrap().clone())?;
    assert!(logs.contains("log capture is live"));
    let debug = format!("{error:?}");
    for value in [
        PASSWORD.to_owned(),
        STANDARD.encode(PASSWORD),
        STANDARD.encode(format!("\0{SENDER}\0{PASSWORD}")),
    ] {
        for (place, text) in [("error", &display), ("error", &debug), ("log", &logs)] {
            assert!(
                !text.contains(&value),
                "the {place} exposed the refused password"
            );
        }
    }
    Ok(())
}

struct LogBuffer(Arc<Mutex<Vec<u8>>>);

impl Write for LogBuffer {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Serves one SMTP login and reports whether AUTH carried `password`. A login is accepted
/// only when it did and `accept` is set.
async fn smtp_probe(listener: TcpListener, password: &str, accept: bool) -> Result<bool> {
    let (stream, _) = listener.accept().await?;
    let mut stream = BufReader::new(stream);
    stream.get_mut().write_all(b"220 fixture ESMTP\r\n").await?;
    let expected = STANDARD.encode(format!("\0{SENDER}\0{password}"));
    let mut matched = false;
    let mut line = String::new();
    while stream.read_line(&mut line).await? != 0 {
        let command = line.trim_end();
        let reply: &[u8] = match command.split_ascii_whitespace().next() {
            Some("EHLO") => b"250-fixture\r\n250 AUTH PLAIN\r\n",
            Some("AUTH") => {
                matched = command.strip_prefix("AUTH PLAIN ") == Some(expected.as_str());
                if matched && accept {
                    b"235 authenticated\r\n"
                } else {
                    b"535 refused\r\n"
                }
            }
            Some("NOOP") => b"250 OK\r\n",
            Some("QUIT") => {
                stream.get_mut().write_all(b"221 bye\r\n").await?;
                break;
            }
            _ => b"500 unexpected command\r\n",
        };
        stream.get_mut().write_all(reply).await?;
        line.clear();
    }
    Ok(matched)
}
