//! A8 witnesses for the native send owner (`comms_activation::outbound`): every send leaves a
//! record of what happened to it. Rows run on an isolated hub with fake channels.

mod channel_commits;
mod channel_fixtures;
mod channel_http;
mod channel_recovery;
mod channel_secrets;
mod channel_tools;
mod drain;
mod fixtures;
mod send_http;
mod send_tools;
mod stored_channel;

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use gobby_comms::adapter::AdapterError;
use gobby_comms::send::{SendError, SendOutcome};
use gobby_daemon::comms_activation::attachment_delivery::{
    ATTACHMENT_NOT_RECORDED, ATTACHMENT_UNAVAILABLE,
};
use gobby_daemon::comms_activation::outbound::NOT_RECORDED;
use serde_json::{Value, json};
use uuid::Uuid;

use self::fixtures::{Answer, BYTES, CONTENT, Kind, Logs, Peer, Rig, WAIT, epoch, reached};

/// Long enough for a test to act while a send waits for the rate limiter.
const BACKOFF: Duration = Duration::from_secs(2);

fn chat() -> Value {
    json!({"platform_destination": "chat-1"})
}

fn report(wrong: &[String]) {
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Row 1.
#[tokio::test]
async fn a_text_send_is_pending_during_the_adapter_call_and_then_sent() -> Result<()> {
    let rig = Rig::open(WAIT).await?;
    let channel = rig.channel("a8-text", "slack", json!({})).await?;
    let (entered, resume) = rig.peer.hold();
    let session = Some(rig.session.to_string());
    let mut send = rig.start(Kind::Text, "a8-text", session.clone(), chat());
    reached(&mut send, &entered).await?;

    let open_transaction: bool = rig
        .pool
        .get()
        .await?
        .query_one(
            "SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE datname = current_database()
             AND application_name = current_setting('application_name')
             AND pid <> pg_backend_pid() AND xact_start IS NOT NULL)",
            &[],
        )
        .await?
        .get(0);
    let row = rig.message(&channel).await?;
    assert_eq!(row["status"], "pending");
    assert_eq!(row["platform_message_id"], Value::Null);
    assert_eq!(row["session_id"], json!(session));
    assert_eq!(row["content"], CONTENT);
    assert_eq!(row["metadata_json"], chat());
    assert_eq!(
        json!(rig.peer.last()?.id),
        row["id"],
        "the adapter gets the row's id"
    );

    resume.notify_one();
    let answer = send.await?;
    assert!(
        !open_transaction,
        "provider call held a database transaction"
    );
    assert!(answer.is_sent(), "{answer:?}");
    let sent = rig.message(&channel).await?;
    assert_eq!(sent["id"], row["id"]);
    assert_eq!(
        (
            &sent["status"],
            &sent["platform_message_id"],
            &sent["error"]
        ),
        (&json!("sent"), &json!("peer-1"), &Value::Null)
    );
    for key in ["id", "status", "platform_message_id", "content", "error"] {
        assert_eq!(answer.message()[key], sent[key], "answer {key}");
    }
    Ok(())
}

/// Row 2.
#[tokio::test]
async fn a_refused_text_send_stores_fixed_text_only() -> Result<()> {
    let rig = Rig::open(WAIT).await?;
    let mut wrong = Vec::new();
    for (name, refusal, text) in [
        (
            "config",
            AdapterError::Config("A8-CONFIG-MARKER".into()),
            "channel configuration refused",
        ),
        (
            "platform",
            AdapterError::Platform("A8-PLATFORM-MARKER".into()),
            "platform call failed",
        ),
        (
            "transient",
            AdapterError::Transient("A8-TRANSIENT-MARKER".into()),
            "platform unavailable",
        ),
        (
            "malformed",
            AdapterError::Malformed,
            "platform answer could not be read",
        ),
        (
            "unsupported",
            AdapterError::Unsupported,
            "operation not supported by this channel",
        ),
    ] {
        let channel = rig.channel(name, "slack", json!({})).await?;
        rig.peer.script(Err(refusal));
        let logs = Logs::capture();
        let answer = rig.send(Kind::Text, name, chat()).await?;
        let logs = logs.finish()?;
        rig.peer.answers.lock().unwrap().clear();
        let row = rig.message(&channel).await.unwrap_or_default();
        let failed = matches!(
            &answer.outcome,
            Ok(SendOutcome::Failed { error: Some(error), .. }) if error == text
        );
        if !failed {
            wrong.push(format!("{name}: answer {:?}", answer.outcome));
        }
        if row["status"] != "failed" || row["error"] != text {
            wrong.push(format!("{name}: row {row}"));
        }
        for (place, shown) in [
            ("row", row.to_string()),
            ("answer", format!("{answer:?}")),
            ("log", logs),
        ] {
            if shown.contains("MARKER") {
                wrong.push(format!("{name}: the {place} carries the platform's text"));
            }
        }
    }
    report(&wrong);
    Ok(())
}

/// Row 3.
#[tokio::test]
async fn an_attachment_send_leaves_a_message_and_a_file_row() -> Result<()> {
    let rig = Rig::open(WAIT).await?;
    let mut wrong = Vec::new();
    for (name, refusal, status) in [
        ("a8-file-sent", None, "sent"),
        (
            "a8-file-refused",
            Some(AdapterError::Platform("A8-PLATFORM-MARKER".into())),
            "failed",
        ),
    ] {
        let channel = rig.channel(name, "slack", json!({})).await?;
        if let Some(refusal) = refusal {
            rig.peer.script(Err(refusal));
        }
        let answer = rig.send(Kind::File, name, chat()).await?;
        let files = rig.attachments(&channel).await?;
        let [file] = files.as_slice() else {
            wrong.push(format!("{name}: {} attachment rows", files.len()));
            continue;
        };
        let row = rig.message(&channel).await?;
        let error = (status == "failed").then_some("platform call failed");
        let attachment = json!(answer.attachment);
        for (what, found, want) in [
            ("status", &row["status"], json!(status)),
            ("error", &row["error"], json!(error)),
            ("content type", &row["content_type"], json!("attachment")),
            ("message id", &file["message_id"], row["id"].clone()),
            ("local path", &file["local_path"], Value::Null),
            ("file name", &file["filename"], json!("note.txt")),
            ("size", &file["size_bytes"], json!(BYTES.len())),
            ("answered id", &answer.message()["id"], row["id"].clone()),
            ("answered file", &attachment["id"], file["id"].clone()),
            (
                "answered parent",
                &attachment["message_id"],
                row["id"].clone(),
            ),
        ] {
            if *found != want {
                wrong.push(format!("{name}: {what} {found}, expected {want}"));
            }
        }
        if answer.is_sent() != (status == "sent") {
            wrong.push(format!("{name}: answer {:?}", answer.outcome));
        }
    }
    report(&wrong);
    Ok(())
}

/// Row 4.
#[tokio::test]
async fn invalid_input_is_refused_before_a_row_or_a_call() -> Result<()> {
    let rig = Rig::open(WAIT).await?;
    let channel = rig.channel("a8-invalid", "slack", json!({})).await?;
    let stranger = Uuid::new_v4().to_string();
    let with_ttl =
        |ttl: Value| json!({"platform_destination": "chat-1", "callback_ttl_seconds": ttl});
    let invalid = |error: String| {
        Ok(SendOutcome::Invalid {
            error,
            error_type: "ValueError".into(),
        })
    };
    let unknown_session = invalid(format!("Unknown session '{stranger}'"));
    let missing = Ok(SendOutcome::NotFound(
        "Channel 'a8-missing' not found or not active".into(),
    ));
    let named = "a8-invalid";
    let mut wrong = Vec::new();
    for (case, kind, name, session, metadata, want) in [
        (
            "text, unknown session",
            Kind::Text,
            named,
            Some(stranger.clone()),
            chat(),
            unknown_session.clone(),
        ),
        (
            "text, ttl of another type",
            Kind::Text,
            named,
            None,
            with_ttl(json!("soon")),
            invalid("Telegram callback_ttl_seconds must be an integer".into()),
        ),
        (
            "text, ttl out of range",
            Kind::Text,
            named,
            None,
            with_ttl(json!(0)),
            invalid("Telegram callback_ttl_seconds must be between 1 and 3600 (got 0)".into()),
        ),
        (
            "text, unknown channel",
            Kind::Text,
            "a8-missing",
            None,
            chat(),
            missing,
        ),
        (
            "attachment, unknown session",
            Kind::File,
            named,
            Some(stranger.clone()),
            chat(),
            unknown_session,
        ),
    ] {
        let before = rig.peer.count();
        let answer = rig.start(kind, name, session, metadata).await?;
        if answer.outcome != want {
            wrong.push(format!("{case}: answer {:?}", answer.outcome));
        }
        if rig.peer.count() != before {
            wrong.push(format!("{case}: the adapter was called"));
        }
        if !rig.messages(&channel).await?.is_empty() {
            wrong.push(format!("{case}: a row was stored"));
        }
    }
    report(&wrong);
    Ok(())
}

/// Rows 5 and 6 through the owner: the facts it loads, and a send without a session, which
/// loads none. The destination table itself is a `gobby-comms` row.
#[tokio::test]
async fn session_facts_reach_the_adapter_only_with_a_session() -> Result<()> {
    let rig = Rig::open(WAIT).await?;
    let session = rig.session;
    rig.channel(
        "a8-topic",
        "telegram",
        json!({
            "default_destination": "fallback",
            "telegram_agent_targets": {"topic:-4212:17": session},
        }),
    )
    .await?;
    let tracked = rig
        .channel(
            "a8-tracked",
            "slack",
            json!({"default_destination": "room"}),
        )
        .await?;
    rig.threads
        .lock()
        .unwrap()
        .track(tracked.id, &session.to_string(), "88");
    let mut wrong = Vec::new();
    for kind in [Kind::Text, Kind::File] {
        for (name, session, destination, thread) in [
            ("a8-topic", Some(session), "-4212", Some("17")),
            ("a8-topic", None, "fallback", None),
            ("a8-tracked", Some(session), "room", Some("88")),
            ("a8-tracked", None, "room", None),
        ] {
            let case = format!("{kind:?} {name}, session {}", session.is_some());
            let before = rig.peer.count();
            rig.start(kind, name, session.map(|id| id.to_string()), json!({}))
                .await?;
            if rig.peer.count() == before {
                wrong.push(format!("{case}: the adapter was not called"));
                continue;
            }
            let sent = rig.peer.last()?;
            let found = (
                sent.platform_destination.as_str(),
                sent.platform_thread_id.as_deref(),
            );
            if found != (destination, thread) {
                wrong.push(format!("{case}: {found:?}"));
            }
        }
    }
    report(&wrong);
    Ok(())
}

/// Rows 5 and 7, the owner's own reads: the reference of the session's identity on the channel
/// and the daemon's Telegram label. The resolved metadata itself is a gobby-comms row.
#[tokio::test]
async fn the_identity_reference_and_the_daemon_label_reach_the_adapter() -> Result<()> {
    let rig = Rig::open(WAIT).await?;
    let session = rig.session;
    let reference = json!({
        "conversation_id": "reference-chat",
        "service_url": "https://service.invalid/a8/",
    });
    let channel = rig.channel("a8-reference", "slack", json!({})).await?;
    rig.execute(&format!(
        "INSERT INTO comms_identities \
         (id, channel_id, external_user_id, session_id, metadata_json) \
         VALUES ('{}', '{}', 'a8-user', '{session}', '{}')",
        Uuid::new_v4(),
        channel.id,
        json!({"conversation_reference": reference}),
    ))
    .await?;
    rig.channel("a8-label", "telegram", json!({})).await?;
    let spoofed = json!({"platform_destination": "4212", "telegram_sender_label": "caller"});
    let labeled =
        |label: String| json!({"platform_destination": "4212", "telegram_sender_label": label});
    let mut wrong = Vec::new();
    for kind in [Kind::Text, Kind::File] {
        for (name, session, given, destination, want) in [
            (
                "a8-reference",
                Some(session),
                json!({}),
                "reference-chat",
                json!({
                    "platform_destination": "reference-chat",
                    "service_url": "https://service.invalid/a8/",
                    "conversation_reference": reference,
                }),
            ),
            ("a8-reference", None, json!({}), "", json!({})),
            (
                "a8-label",
                Some(session),
                spoofed.clone(),
                "4212",
                labeled(format!("Responder ({session})")),
            ),
            (
                "a8-label",
                None,
                spoofed.clone(),
                "4212",
                labeled("System (gobby)".into()),
            ),
        ] {
            let case = format!("{kind:?} {name}, session {}", session.is_some());
            let before = rig.peer.count();
            rig.start(kind, name, session.map(|id| id.to_string()), given)
                .await?;
            if rig.peer.count() == before {
                wrong.push(format!("{case}: the adapter was not called"));
                continue;
            }
            let sent = rig.peer.last()?;
            let metadata = Value::Object(sent.metadata);
            if sent.platform_destination != destination || metadata != want {
                wrong.push(format!(
                    "{case}: {:?} {metadata}",
                    sent.platform_destination
                ));
            }
        }
    }
    report(&wrong);
    Ok(())
}

async fn dropped_caller(rig: &Rig, kind: Kind, in_adapter: bool) -> Result<()> {
    let name = format!("a8-dropped-{kind:?}-{in_adapter}");
    let channel = rig.channel(&name, "slack", json!({})).await?;
    if in_adapter {
        let (entered, resume) = rig.peer.hold();
        let mut send = rig.start(kind, &name, None, chat());
        reached(&mut send, &entered).await?;
        let pending = rig.until(&channel, "pending", None).await;
        send.abort();
        ensure!(send.await.is_err_and(|error| error.is_cancelled()));
        resume.notify_one();
        pending?;
    } else {
        rig.limiter.set_backoff(channel.id, BACKOFF);
        let send = rig.start(kind, &name, None, chat());
        rig.until(&channel, "pending", Some(&send)).await?;
        send.abort();
        ensure!(send.await.is_err_and(|error| error.is_cancelled()));
    }
    rig.until(&channel, "sent", None).await?;
    Ok(())
}

/// Row 8.
#[tokio::test]
async fn a_dropped_caller_does_not_leave_a_pending_row() -> Result<()> {
    let rig = Rig::open(WAIT).await?;
    let mut wrong = Vec::new();
    for kind in [Kind::Text, Kind::File] {
        for in_adapter in [false, true] {
            if let Err(error) = dropped_caller(&rig, kind, in_adapter).await {
                wrong.push(format!("{kind:?}, in the adapter {in_adapter}: {error}"));
            }
        }
    }
    report(&wrong);
    Ok(())
}

/// Lines of a captured log that name a message row.
fn lines<'a>(logs: &'a str, row: &Value) -> Vec<&'a str> {
    let id = row["id"].as_str().expect("a row has a text id");
    logs.lines().filter(|line| line.contains(id)).collect()
}

/// Row 9 (a).
#[tokio::test]
async fn a_result_that_cannot_be_stored_still_answers_sent() -> Result<()> {
    let rig = Rig::open(WAIT).await?;
    let channel = rig.channel("a8-taken", "slack", json!({})).await?;
    let earlier = Uuid::new_v4();
    rig.execute(&format!(
        "INSERT INTO comms_messages \
         (id, channel_id, direction, content, platform_message_id, status, metadata_json) \
         VALUES ('{earlier}', '{}', 'outbound', 'earlier', 'A8-TAKEN-ID', 'sent', \
                 '{{\"platform_destination\": \"A8-TAKEN-CHAT\"}}')",
        channel.id
    ))
    .await?;
    rig.peer.script(Ok(Some("A8-TAKEN-ID".into())));
    let logs = Logs::capture();
    let destination = json!({"platform_destination": "A8-TAKEN-CHAT"});
    let answer = rig.send(Kind::Text, "a8-taken", destination).await?;
    let logs = logs.finish()?;
    assert!(answer.is_sent(), "{answer:?}");

    let rows = rig.messages(&channel).await?;
    let row = rows
        .iter()
        .find(|row| row["id"] != json!(earlier))
        .context("the send's own row")?;
    assert_eq!(row["status"], "pending");
    let named = lines(&logs, row);
    assert_eq!(named.len(), 1, "one line names the row: {named:?}");
    assert!(named[0].contains("23505"), "the SQLSTATE: {}", named[0]);
    for private in ["A8-TAKEN-ID", "A8-TAKEN-CHAT", CONTENT, "duplicate key"] {
        assert!(!logs.contains(private), "the log carries {private}");
    }
    let heard = rig.events.drain();
    assert_eq!(heard.len(), 1, "{heard:?}");
    assert_eq!(
        (heard[0].status.as_str(), heard[0].stored.as_str()),
        ("sent", "pending")
    );
    Ok(())
}

/// Row 9 (b).
#[tokio::test]
async fn a_result_without_a_pending_row_is_logged_and_changes_nothing() -> Result<()> {
    let rig = Rig::open(WAIT).await?;
    let channel = rig.channel("a8-settled", "slack", json!({})).await?;
    let (entered, resume) = rig.peer.hold();
    let logs = Logs::capture();
    let mut send = rig.start(Kind::Text, "a8-settled", None, chat());
    reached(&mut send, &entered).await?;
    rig.execute("UPDATE comms_messages SET status = 'failed', error = 'settled elsewhere'")
        .await?;
    let settled = rig.message(&channel).await?;
    resume.notify_one();
    let answer = send.await?;
    let logs = logs.finish()?;
    assert!(answer.is_sent(), "{answer:?}");
    assert_eq!(rig.message(&channel).await?, settled);
    let named = lines(&logs, &settled);
    assert_eq!(named.len(), 1, "one line names the row: {named:?}");
    let heard = rig.events.drain();
    assert_eq!(heard.len(), 1, "{heard:?}");
    assert_eq!(heard[0].status, "sent");
    Ok(())
}

/// Row 10.
#[tokio::test]
async fn a_refused_rate_limit_wait_leaves_a_failed_row() -> Result<()> {
    let rig = Rig::open(Duration::from_millis(1)).await?;
    let mut wrong = Vec::new();
    for (kind, name) in [(Kind::Text, "a8-wait-text"), (Kind::File, "a8-wait-file")] {
        let channel = rig.channel(name, "slack", json!({})).await?;
        rig.limiter.set_backoff(channel.id, WAIT);
        let answer = rig.send(kind, name, chat()).await?;
        if !matches!(answer.outcome, Ok(SendOutcome::Failed { .. })) {
            wrong.push(format!("{name}: answer {:?}", answer.outcome));
        }
        let row = rig.message(&channel).await.unwrap_or_default();
        if row["status"] != "failed" || row["error"] != "rate limit wait exceeded" {
            wrong.push(format!("{name}: row {row}"));
        }
    }
    if rig.peer.count() != 0 {
        wrong.push(format!("the adapter was called {} times", rig.peer.count()));
    }
    report(&wrong);
    Ok(())
}

/// Row 11.
#[tokio::test]
async fn a_proactive_send_records_its_outcome() -> Result<()> {
    let rig = Rig::open(WAIT).await?;
    let config = json!({"default_destination": "never-used"});
    let teams = rig.channel("a8-teams", "teams", config.clone()).await?;
    let slack = rig.channel("a8-slack", "slack", config).await?;

    let answer = rig.send(Kind::Proactive, "a8-teams", chat()).await?;
    assert!(answer.is_sent(), "{answer:?}");
    let row = rig.message(&teams).await?;
    assert_eq!(row["status"], "sent");
    assert_eq!(row["content_type"], "adaptive_card");
    assert_eq!(row["metadata_json"], chat(), "only the destination");
    let heard = rig.events.drain();
    assert_eq!(heard.len(), 1, "{heard:?}");
    let calls = rig.peer.count();

    let answer = rig.send(Kind::Proactive, "a8-slack", chat()).await?;
    let refused = SendOutcome::Invalid {
        error: "Channel 'a8-slack' does not support proactive messaging".into(),
        error_type: "ValueError".into(),
    };
    assert_eq!(answer.outcome, Ok(refused));
    let row = rig.message(&slack).await?;
    assert_eq!(row["status"], "failed");
    assert_eq!(row["error"], "operation not supported by this channel");
    assert_eq!(rig.events.drain(), Vec::new(), "no event");
    assert_eq!(rig.peer.count(), calls, "no text send took its place");
    Ok(())
}

/// Row 21. `DeliveryError::NotRecorded` itself is a row of the attachment suite.
#[tokio::test]
async fn a_send_that_cannot_be_recorded_is_not_sent() -> Result<()> {
    let rig = Rig::open(WAIT).await?;
    rig.channel("a8-refused-insert", "slack", json!({})).await?;
    rig.change_schema(
        "ALTER TABLE comms_messages ADD CONSTRAINT a8_refuse_outbound \
         CHECK (direction <> 'outbound')",
    )
    .await?;
    let mut wrong = Vec::new();
    for (kind, text) in [
        (Kind::Text, NOT_RECORDED),
        (Kind::File, ATTACHMENT_NOT_RECORDED),
    ] {
        let destination = json!({"platform_destination": "A8-REFUSED-CHAT"});
        let logs = Logs::capture();
        let answer = rig.send(kind, "a8-refused-insert", destination).await?;
        let logs = logs.finish()?;
        if answer.outcome != Err(SendError::Raised(text.into())) {
            wrong.push(format!("{kind:?}: answer {:?}", answer.outcome));
        }
        for private in [
            "a8_refuse_outbound",
            "Failing row",
            "A8-REFUSED-CHAT",
            CONTENT,
        ] {
            if logs.contains(private) {
                wrong.push(format!("{kind:?}: the log carries {private}"));
            }
        }
    }
    if rig.peer.count() != 0 {
        wrong.push(format!("the adapter was called {} times", rig.peer.count()));
    }
    report(&wrong);
    Ok(())
}

/// Row 22.
#[tokio::test]
async fn each_send_fires_one_event_after_its_row_is_stored() -> Result<()> {
    let rig = Rig::open(WAIT).await?;
    let mut wrong = Vec::new();
    let mut cases = 0;
    for broken in [false, true] {
        *rig.events.broken.lock().unwrap() = broken;
        for (kind, event) in [
            (Kind::Text, "message_sent"),
            (Kind::Proactive, "message_sent"),
            (Kind::File, "attachment_sent"),
        ] {
            for status in ["sent", "failed"] {
                cases += 1;
                let name = format!("a8-event-{cases}");
                let case = format!("{kind:?}, {status}, broken port {broken}");
                // Teams takes proactive sends; it takes no file bytes.
                let channel_type = if kind == Kind::Proactive {
                    "teams"
                } else {
                    "slack"
                };
                let channel = rig.channel(&name, channel_type, json!({})).await?;
                if status == "failed" {
                    rig.peer
                        .script(Err(AdapterError::Platform("synthetic".into())));
                }
                let answer = rig.send(kind, &name, chat()).await?;
                rig.peer.answers.lock().unwrap().clear();
                if answer.message()["status"] != status {
                    wrong.push(format!("{case}: answer {:?}", answer.outcome));
                }
                let row = rig.message(&channel).await.unwrap_or_default();
                let heard: Vec<_> = rig
                    .events
                    .drain()
                    .into_iter()
                    .map(|heard| {
                        let id = json!(heard.message);
                        (heard.name, id, heard.status, heard.stored)
                    })
                    .collect();
                let want = (
                    event,
                    row["id"].clone(),
                    status.to_owned(),
                    status.to_owned(),
                );
                if heard != [want] {
                    wrong.push(format!("{case}: events {heard:?}"));
                }
            }
        }
    }
    report(&wrong);
    Ok(())
}

/// Row 24.
#[tokio::test]
async fn a_channel_replaced_during_the_wait_gets_no_call() -> Result<()> {
    let rig = Rig::open(WAIT).await?;
    let mut wrong = Vec::new();
    for (kind, new_id) in [(Kind::Text, true), (Kind::File, false)] {
        let name = format!("a8-replaced-{kind:?}");
        let channel = rig.channel(&name, "slack", json!({})).await?;
        let before = rig.peer.count();
        rig.limiter.set_backoff(channel.id, BACKOFF);
        let send = rig.start(kind, &name, None, chat());
        if let Err(error) = rig.until(&channel, "pending", Some(&send)).await {
            wrong.push(format!("{kind:?}: {error}"));
            continue;
        }
        let mut replacement = channel.clone();
        if new_id {
            replacement.id = Uuid::new_v4();
        }
        let successor = Arc::new(Peer::default());
        rig.channels.put(&replacement, successor.clone());
        let answer = send.await?;
        if !matches!(answer.outcome, Ok(SendOutcome::Failed { .. })) {
            wrong.push(format!("{kind:?}: answer {:?}", answer.outcome));
        }
        let row = rig.message(&channel).await?;
        if row["status"] != "failed" || row["error"] != "channel is no longer active" {
            wrong.push(format!("{kind:?}: row {row}"));
        }
        if rig.peer.count() != before || successor.count() != 0 {
            wrong.push(format!("{kind:?}: an adapter was called"));
        }
    }
    report(&wrong);
    Ok(())
}

/// How the lease a send started under ends.
#[derive(Clone, Copy, Debug)]
enum Loss {
    Superseded,
    Revoked,
    /// The pool is already armed for the daemon's next lease.
    Next,
}

/// The row stays pending, because a daemon without the lease may not change it.
#[tokio::test]
async fn a_lease_lost_during_the_wait_sends_nothing() -> Result<()> {
    let rig = Rig::open(WAIT).await?;
    let mut wrong = Vec::new();
    let mut epoch = 0;
    for (loss, captured) in [
        (Loss::Superseded, false),
        (Loss::Revoked, false),
        (Loss::Next, false),
        (Loss::Next, true),
    ] {
        for (kind, refused) in [
            (Kind::Text, SendError::Unavailable),
            (Kind::File, SendError::Raised(ATTACHMENT_UNAVAILABLE.into())),
        ] {
            let case = format!("{loss:?} {kind:?}, caller capture {captured}");
            let name = format!("a8-lease-{loss:?}-{kind:?}-{captured}");
            let channel = rig.channel(&name, "slack", json!({})).await?;
            epoch += 1;
            rig.take_lease(epoch).await?;
            rig.limiter.set_backoff(channel.id, BACKOFF);
            let before = rig.peer.count();
            let destination = json!({"platform_destination": "A8-LEASE-CHAT"});
            let logs = Logs::capture();
            let mut send = None;
            let start = async { send = Some(rig.start(kind, &name, None, destination)) };
            if captured {
                rig.pool.capture_fence().scope(start).await;
            } else {
                start.await;
            }
            let send = send.context("the send started")?;
            if let Err(error) = rig.until(&channel, "pending", Some(&send)).await {
                wrong.push(format!("{case}: {error}"));
                continue;
            }
            epoch += 1;
            match loss {
                Loss::Superseded => rig.supersede(epoch).await?,
                Loss::Revoked => rig.pool.revoke_fence(),
                Loss::Next => rig.take_lease(epoch).await?,
            }
            let answer = send.await?;
            let logs = logs.finish()?;
            if answer.outcome != Err(refused) {
                wrong.push(format!("{case}: answer {:?}", answer.outcome));
            }
            let row = rig.message(&channel).await?;
            if row["status"] != "pending" {
                wrong.push(format!("{case}: row {row}"));
            }
            let named = lines(&logs, &row);
            if named.len() != 1 {
                wrong.push(format!("{case}: lines that name the row: {named:?}"));
            }
            if logs.contains("A8-LEASE-CHAT") || logs.contains(CONTENT) {
                wrong.push(format!("{case}: the log carries the message"));
            }
            if rig.peer.count() != before {
                wrong.push(format!("{case}: the adapter was called"));
            }
            let heard = rig.events.drain();
            if !heard.is_empty() {
                wrong.push(format!("{case}: {heard:?}"));
            }
        }
    }
    report(&wrong);
    Ok(())
}

/// The message is out, so the answer says so, although this daemon may no longer store it.
#[tokio::test]
async fn a_lease_lost_during_the_adapter_call_still_answers_sent() -> Result<()> {
    let rig = Rig::open(WAIT).await?;
    let channel = rig.channel("a8-lease-call", "slack", json!({})).await?;
    rig.take_lease(1).await?;
    let (entered, resume) = rig.peer.hold();
    let logs = Logs::capture();
    let destination = json!({"platform_destination": "A8-LEASE-CHAT"});
    let mut send = rig.start(Kind::Text, "a8-lease-call", None, destination);
    reached(&mut send, &entered).await?;
    rig.supersede(2).await?;
    resume.notify_one();
    let answer = send.await?;
    let logs = logs.finish()?;
    assert!(answer.is_sent(), "{answer:?}");
    let row = rig.message(&channel).await?;
    assert_eq!(row["status"], "pending");
    let named = lines(&logs, &row);
    assert_eq!(named.len(), 1, "one line names the row: {named:?}");
    for private in ["A8-LEASE-CHAT", CONTENT, "peer-1"] {
        assert!(!logs.contains(private), "the log carries {private}");
    }
    Ok(())
}

/// Row 25. No wait here fits the limiter's longest one, so the sends that pass count the burst.
/// At one token a minute none comes back during the test. The rate values are a `gobby-comms`
/// row.
#[tokio::test]
async fn the_limiter_uses_the_channel_then_the_configuration() -> Result<()> {
    let rig = Rig::open(Duration::from_millis(1)).await?;
    let mut wrong = Vec::new();
    for (name, burst, config, want) in [
        ("own", 3, json!({"rate_limit_per_minute": 1, "burst": 2}), 2),
        ("configured", 3, json!({}), 3),
        ("changed", 4, json!({}), 4),
        (
            "zero",
            4,
            json!({"rate_limit_per_minute": 0, "burst": 0}),
            4,
        ),
        (
            "negative",
            4,
            json!({"rate_limit_per_minute": -1, "burst": -2}),
            4,
        ),
        (
            "text",
            4,
            json!({"rate_limit_per_minute": "1", "burst": "2"}),
            4,
        ),
    ] {
        rig.config.send_replace(epoch(1, burst));
        rig.channel(name, "slack", config).await?;
        let before = rig.peer.count();
        for _ in 0..6 {
            let _: Answer = rig.send(Kind::Text, name, chat()).await?;
        }
        let passed = rig.peer.count() - before;
        if passed != want {
            wrong.push(format!("{name}: {passed} sends passed, expected {want}"));
        }
    }
    report(&wrong);
    Ok(())
}

/// Row 26.
#[tokio::test]
async fn daemon_owned_metadata_from_a_caller_is_dropped() -> Result<()> {
    let rig = Rig::open(WAIT).await?;
    let given = json!({
        "callback_action": "ask_user_question",
        "callback_status": "ok",
        "callback_state": "x",
        "callback_a8_invented": "x",
        "callback_ttl_seconds": 60,
        "transcript_message_id": "x",
        "transcript_a8_invented": "x",
        "agent_channel_id": "x",
        "operator_pending": true,
        "attachment_sha256": "x",
        "pending_question_id": "x",
        "inline_keyboard": [],
        "platform_destination": "chat-1",
        "fixture_note": "kept",
    });
    let kept = json!({
        "callback_ttl_seconds": 60,
        "platform_destination": "chat-1",
        "fixture_note": "kept",
    });
    let mut kept_text = kept.clone();
    kept_text["inline_keyboard"] = json!([]);
    let mut wrong = Vec::new();
    for (kind, name, want) in [
        (Kind::File, "a8-keys-file", kept),
        (Kind::Text, "a8-keys-text", kept_text),
    ] {
        let channel = rig.channel(name, "slack", json!({})).await?;
        let before = rig.peer.count();
        rig.send(kind, name, given.clone()).await?;
        if rig.peer.count() == before {
            wrong.push(format!("{name}: the adapter was not called"));
        } else {
            let sent = Value::Object(rig.peer.last()?.metadata);
            if sent != want {
                wrong.push(format!("{name}: sent {sent}"));
            }
        }
        let row = rig.message(&channel).await.unwrap_or_default();
        if row["metadata_json"] != want {
            wrong.push(format!("{name}: stored {}", row["metadata_json"]));
        }
    }
    report(&wrong);
    Ok(())
}
