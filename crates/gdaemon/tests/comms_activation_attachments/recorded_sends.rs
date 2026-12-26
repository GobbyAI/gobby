//! A8 rows on the attachment delivery rig: a resend is recorded, and a send that cannot be
//! recorded is not sent.

use anyhow::Result;
use gobby_daemon::comms_activation::attachment_delivery::DeliveryError;
use serde_json::{Map, Value, json};

use super::{DEST_B, Rig, channel, to};

/// Row 27. The keys the daemon owns are dropped here too, as in row 26.
#[tokio::test(flavor = "current_thread")]
async fn a_resend_leaves_a_message_and_an_attachment_row() -> Result<()> {
    let rig = Rig::open().await?;
    let stored = rig.store("a8-resent", b"a8 resent bytes").await?;
    let config = Map::from_iter([("default_destination".into(), json!("a8-default"))]);
    let with_default = channel("a8-with-default", "slack", config);
    rig.connect(&with_default, rig.adapter.on(&with_default.name))
        .await?;
    let mut wrong = Vec::new();
    for (name, given, destination) in [
        (&rig.b.name, Some(DEST_B), DEST_B),
        (&with_default.name, None, "a8-default"),
    ] {
        let before = rig.rows().await?;
        let mut target = to(name, given);
        for key in [
            "callback_action",
            "callback_status",
            "callback_state",
            "callback_a8_invented",
            "callback_ttl_seconds",
            "transcript_message_id",
            "transcript_a8_invented",
            "agent_channel_id",
            "operator_pending",
            "attachment_sha256",
            "pending_question_id",
            "inline_keyboard",
            "fixture_note",
        ] {
            target.metadata.insert(key.into(), json!("x"));
        }
        let kept = json!({
            "callback_ttl_seconds": "x",
            "fixture_note": "x",
            "platform_destination": destination,
        });
        let answer = rig
            .delivery
            .resend(rig.a.id, stored.attachment, &target)
            .await;
        assert_eq!(answer, Ok(Some("a4-sent".into())), "{name}");
        let sent = Value::Object(rig.adapter.shared.metadata.lock().unwrap().clone());
        if sent != kept {
            wrong.push(format!("{name}: sent {sent}"));
        }
        let after = rig.rows().await?;
        if after != (before.0 + 1, before.1 + 1) {
            wrong.push(format!("{name}: rows {before:?}, then {after:?}"));
            continue;
        }
        let (message, attachment) = rig.last_send().await?;
        for (what, found, want) in [
            ("status", &message["status"], json!("sent")),
            (
                "platform id",
                &message["platform_message_id"],
                json!("a4-sent"),
            ),
            ("session", &message["session_id"], Value::Null),
            ("metadata", &message["metadata_json"], kept),
            ("local path", &attachment["local_path"], Value::Null),
            ("file name", &attachment["filename"], json!("inbound.bin")),
        ] {
            if *found != want {
                wrong.push(format!("{name}: {what} {found}, expected {want}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    Ok(())
}

/// Row 21, at the delivery seam.
#[tokio::test(flavor = "current_thread")]
async fn an_attachment_that_cannot_be_recorded_is_not_sent() -> Result<()> {
    let rig = Rig::open().await?;
    let file = rig.file("a8/report.bin", b"a8 unrecorded bytes")?;
    let url = rig._database.url().to_owned();
    tokio::task::spawn_blocking(move || {
        let mut client = gobby_core::postgres::connect_readwrite_without_grant(&url)?;
        client.batch_execute(
            "ALTER TABLE comms_messages ADD CONSTRAINT a8_refuse_outbound \
             CHECK (direction <> 'outbound')",
        )?;
        anyhow::Ok(())
    })
    .await??;
    let answer = rig.send(&file, &to(&rig.b.name, Some(DEST_B))).await;
    assert_eq!(answer, Err(DeliveryError::NotRecorded));
    assert!(rig.adapter.sent().is_empty(), "the adapter was called");
    Ok(())
}
