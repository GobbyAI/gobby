use std::sync::Arc;

use anyhow::{Context, Result};
use gobby_comms::{model::CommsMessage, store};
use gobby_daemon::comms_activation::outbound::SendEnd;
use serde_json::{Map, Value, json};
use tokio::sync::Notify;
use tokio::time::{Duration, Instant, sleep, timeout};
use uuid::Uuid;

use super::super::WAIT;
use super::super::native_actions::eventually;
use super::{
    CommsActivation, Rig, TelegramLoopback, restart_transcript_owner, rig_with_channel,
    sink_failure,
};

#[tokio::test]
async fn transcript_manifest_is_stable_for_equal_provider_payloads() -> Result<()> {
    let (rig, telegram, session) = rig_with_channel(true).await?;
    let mirror = rig.activation.new_transcript_mirror();
    let session_id = session.to_string();
    for (key, content) in [
        ("render-a", "first transcript"),
        ("render-b", "first transcript"),
        ("render-c", "other transcript"),
    ] {
        assert_eq!(
            mirror
                .mirror_session_message(&session_id, key, content, None)
                .await,
            Ok(()),
            "an attached transcript must send through the native mirror"
        );
    }
    let calls = telegram.calls("sendMessage");
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[0], calls[1]);
    assert_ne!(calls[0]["text"], calls[2]["text"]);
    assert!(calls.iter().all(|call| call.get("reply_markup").is_none()));

    let first = transcript_delivery_row(&rig, session, "render-a").await?;
    let second = transcript_delivery_row(&rig, session, "render-b").await?;
    let changed = transcript_delivery_row(&rig, session, "render-c").await?;
    let manifest = &first.metadata_json["transcript_render_manifest"];
    assert_eq!(manifest["version"], 1);
    assert_eq!(manifest["part_count"], 1);
    assert_eq!(manifest["digest"], actual_payload_digest(&calls[..1])?);
    assert_eq!(
        manifest,
        &second.metadata_json["transcript_render_manifest"]
    );
    let changed_digest = &changed.metadata_json["transcript_render_manifest"]["digest"];
    assert_eq!(changed_digest, &actual_payload_digest(&calls[2..])?);
    assert_ne!(&manifest["digest"], changed_digest);
    rig.activation.runtime().stop().await;
    Ok(())
}

#[tokio::test]
async fn restarted_transcript_mirror_sends_only_the_unconfirmed_parts() -> Result<()> {
    let (rig, telegram, session) = rig_with_channel(true).await?;
    let content = "A".repeat(5_000);
    let pending = interrupt_multipart_transcript(&rig, &telegram, session, &content).await?;
    let initial_calls = telegram.calls("sendMessage");
    assert!(initial_calls[1].get("link_preview_options").is_none());
    let initial_ids = &pending.metadata_json["platform_message_ids"];
    let first_id = initial_ids[0].as_str().context("first confirmed part ID")?;
    let mirror = rig.activation.new_transcript_mirror();
    mirror
        .retry_transcript_deliveries(&session.to_string())
        .await?;
    assert_eq!(
        telegram.calls("sendMessage"),
        initial_calls,
        "retry cooldown must suppress sends"
    );

    let changed = rig
        .pool
        .get()
        .await?
        .execute(
            "UPDATE sessions SET source = 'claude' WHERE id = $1",
            &[&session],
        )
        .await?;
    assert_eq!(changed, 1, "the live sender label changes before the retry");
    make_transcript_due(&rig, pending.id, None).await?;
    rig.activation.runtime().stop().await;
    let changed = rig
        .pool
        .get()
        .await?
        .execute(
            "UPDATE comms_channels SET config_json = config_json || $2::jsonb WHERE id = $1",
            &[
                &pending.channel_id,
                &json!({"link_preview_options": {"is_disabled": true}}),
            ],
        )
        .await?;
    assert_eq!(changed, 1, "the active default changes before the retry");
    let restarted = restart_with_transcript_channel(&rig, &telegram).await?;
    let mirror = restarted.new_transcript_mirror();
    let session_id = session.to_string();
    assert!(
        mirror
            .get_transcript_delivery(&session_id, "multipart#0")
            .await?
    );
    mirror.retry_transcript_deliveries(&session_id).await?;
    let sent = transcript_delivery_row(&rig, session, "multipart#0").await?;
    assert_eq!(sent.id, pending.id);
    assert_eq!(sent.status, "sent");
    assert_eq!(sent.platform_message_id.as_deref(), Some(first_id));
    let completed_ids = sent.metadata_json["platform_message_ids"]
        .as_array()
        .context("confirmed parts")?;
    assert_eq!(completed_ids.len(), 2);
    assert_eq!(completed_ids[0], first_id);
    assert_eq!(
        sent.metadata_json["transcript_render_manifest"],
        pending.metadata_json["transcript_render_manifest"]
    );
    let calls = telegram.calls("sendMessage");
    assert_eq!(calls.len(), 3);
    assert_eq!(
        calls[2], initial_calls[1],
        "only the unconfirmed request can recur"
    );
    mirror
        .mirror_session_message(
            &session_id,
            "multipart#0",
            &content,
            Some(&multipart_order(0)),
        )
        .await?;
    assert_eq!(
        telegram.calls("sendMessage"),
        calls,
        "a sent row is final across owner restart"
    );
    restarted.runtime().stop().await;
    Ok(())
}

/// The part in progress is confirmed inside the end's time. The ledger keeps the rest for the
/// next lease.
#[tokio::test]
async fn the_end_of_a_lease_sends_no_further_part_and_the_next_lease_resumes() -> Result<()> {
    let (rig, telegram, session) = rig_with_channel(true).await?;
    let release = Arc::new(Notify::new());
    telegram
        .requests
        .lock()
        .expect("loopback requests")
        .hold_next_send = Some(release.clone());
    let mirror = rig.activation.new_transcript_mirror();
    let session_id = session.to_string();
    let reply = tokio::spawn({
        let (mirror, session_id) = (mirror.clone(), session_id.clone());
        let (content, order) = ("A".repeat(5_000), multipart_order(0));
        async move {
            mirror
                .mirror_session_message(&session_id, "multipart#0", &content, Some(&order))
                .await
        }
    });
    eventually("the first part is sent", async || {
        Ok(telegram.calls("sendMessage").len() == 1)
    })
    .await?;

    let sender = rig.activation.sender();
    let cut = Instant::now() + WAIT;
    let record = cut + Duration::from_millis(500);
    tokio::join!(sender.close(SendEnd::Drain { cut, record }), async {
        sleep(Duration::from_millis(200)).await;
        release.notify_one();
    });
    let ended = timeout(WAIT, reply).await??;
    assert_eq!(
        telegram.calls("sendMessage").len(),
        1,
        "a part was sent after the end began: {ended:?}"
    );
    assert!(ended.is_err(), "the reply is not complete");
    let kept = transcript_delivery_row(&rig, session, "multipart#0").await?;
    let parts = kept.metadata_json["platform_message_ids"].as_array();
    assert_eq!(parts.map(Vec::len), Some(1), "the confirmed part is stored");

    sender.open();
    make_transcript_due(&rig, kept.id, None).await?;
    mirror.retry_transcript_deliveries(&session_id).await?;
    let calls = telegram.calls("sendMessage");
    assert_eq!(calls.len(), 2);
    assert_ne!(calls[0], calls[1], "only the unconfirmed part is sent");
    let sent = transcript_delivery_row(&rig, session, "multipart#0").await?;
    assert_eq!(sent.status, "sent");
    rig.activation.runtime().stop().await;
    Ok(())
}

#[tokio::test]
async fn changed_transcript_payload_fails_without_sending_and_unblocks_later_block() -> Result<()> {
    let (rig, telegram, session) = rig_with_channel(true).await?;
    let content = "A".repeat(5_000);
    let pending = interrupt_multipart_transcript(&rig, &telegram, session, &content).await?;
    let mirror = rig.activation.new_transcript_mirror();
    let session_id = session.to_string();
    let later = "later transcript block";
    mirror
        .hold_transcript_message(&session_id, "multipart", later, &multipart_order(1))
        .await?;
    let held = transcript_delivery_row(&rig, session, "multipart").await?;
    assert_eq!(held.metadata_json["transcript_delivery_attempt"], 0);

    let changed = "B".repeat(content.len());
    make_transcript_due(&rig, pending.id, Some(&changed)).await?;
    rig.activation.runtime().stop().await;
    let restarted = restart_with_transcript_channel(&rig, &telegram).await?;
    let mirror = restarted.new_transcript_mirror();
    let initial_calls = telegram.calls("sendMessage");
    // The first retry must terminalize the changed row. The picker may send the
    // later block in that pass or the next, but neither pass may send the mismatch.
    let _ = mirror.retry_transcript_deliveries(&session_id).await;
    let failed = transcript_delivery_row(&rig, session, "multipart#0").await?;
    assert_eq!(failed.status, "failed");
    assert_eq!(
        failed.error.as_deref(),
        Some("Transcript render does not match its confirmed parts")
    );
    assert_eq!(failed.metadata_json["transcript_delivery_attempt"], 3);
    assert!(failed.metadata_json.get("transcript_claim_id").is_none());
    assert_eq!(
        failed.metadata_json["platform_message_ids"],
        pending.metadata_json["platform_message_ids"]
    );
    assert_eq!(
        failed.metadata_json["transcript_render_manifest"],
        pending.metadata_json["transcript_render_manifest"]
    );
    mirror.retry_transcript_deliveries(&session_id).await?;
    let calls = telegram.calls("sendMessage");
    assert_eq!(calls.len(), initial_calls.len() + 1);
    assert_eq!(&calls[..initial_calls.len()], initial_calls);
    assert!(
        calls[initial_calls.len()]["text"]
            .as_str()
            .is_some_and(|text| text.contains(later))
    );
    let sent = transcript_delivery_row(&rig, session, "multipart").await?;
    assert_eq!(sent.id, held.id);
    assert_eq!(sent.status, "sent");
    restarted.runtime().stop().await;
    Ok(())
}

#[tokio::test]
async fn a_transcript_part_with_no_durable_acknowledgment_can_retry() -> Result<()> {
    let (rig, telegram, session) = rig_with_channel(true).await?;
    telegram
        .requests
        .lock()
        .expect("loopback requests")
        .lose_next_send_ack = true;
    let mirror = rig.activation.new_transcript_mirror();
    let session_id = session.to_string();
    let key = "lost-ack";
    assert!(
        mirror
            .mirror_session_message(&session_id, key, "ambiguous reply", None)
            .await
            .is_err()
    );
    let calls = telegram.calls("sendMessage");
    assert_eq!(
        calls.len(),
        1,
        "an ambiguous acknowledgment must end this attempt"
    );
    let failed = transcript_delivery_row(&rig, session, key).await?;
    assert_eq!(failed.status, "failed");
    assert_eq!(failed.metadata_json["transcript_delivery_attempt"], 1);
    assert!(failed.platform_message_id.is_none());
    assert!(
        failed
            .metadata_json
            .get("platform_message_ids")
            .is_none_or(|ids| ids == &json!([]))
    );

    make_transcript_due(&rig, failed.id, None).await?;
    mirror.retry_transcript_deliveries(&session_id).await?;
    let retried = telegram.calls("sendMessage");
    assert_eq!(retried.len(), 2);
    assert_eq!(
        retried[0], retried[1],
        "the unconfirmed payload may recur once"
    );
    let sent = transcript_delivery_row(&rig, session, key).await?;
    assert_eq!(sent.status, "sent");
    assert_eq!(sent.metadata_json["transcript_delivery_attempt"], 2);
    assert_eq!(
        sent.metadata_json["platform_message_ids"]
            .as_array()
            .map(Vec::len),
        Some(1)
    );
    rig.activation.runtime().stop().await;
    Ok(())
}

async fn interrupt_multipart_transcript(
    rig: &Rig,
    telegram: &TelegramLoopback,
    session: Uuid,
    content: &str,
) -> Result<CommsMessage> {
    telegram
        .requests
        .lock()
        .expect("loopback requests")
        .rate_limit_after = Some(1);
    let mirror = rig.activation.new_transcript_mirror();
    assert!(
        mirror
            .mirror_session_message(
                &session.to_string(),
                "multipart#0",
                content,
                Some(&multipart_order(0))
            )
            .await
            .is_err()
    );
    let calls = telegram.calls("sendMessage");
    assert_eq!(
        calls.len(),
        2,
        "the provider acknowledged one part, then returned a single 429"
    );
    assert_ne!(
        calls[0], calls[1],
        "the second request is for a different part"
    );
    let row = transcript_delivery_row(rig, session, "multipart#0").await?;
    assert_eq!(row.status, "failed");
    assert_eq!(row.metadata_json["transcript_delivery_attempt"], 1);
    assert_eq!(
        row.metadata_json["transcript_render_manifest"]["part_count"],
        2
    );
    assert_eq!(
        row.metadata_json["transcript_render_manifest"]["digest"],
        actual_payload_digest(&calls)?
    );
    assert!(
        row.metadata_json["transcript_retry_at"]
            .as_f64()
            .is_some_and(|retry| retry > 0.0)
    );
    assert_eq!(
        row.metadata_json["platform_message_ids"]
            .as_array()
            .map(Vec::len),
        Some(1)
    );
    assert!(row.platform_message_id.is_none());
    Ok(row)
}

fn multipart_order(index: u32) -> Map<String, Value> {
    Map::from_iter([
        ("transcript_turn_id".to_owned(), json!("multipart")),
        ("transcript_block_index".to_owned(), json!(index)),
    ])
}

fn actual_payload_digest(calls: &[Value]) -> Result<String> {
    use sha2::{Digest, Sha256};
    let versioned_manifest = json!({"version": 1, "parts": calls});
    Ok(format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&versioned_manifest)?)
    ))
}

async fn restart_with_transcript_channel(
    rig: &Rig,
    telegram: &TelegramLoopback,
) -> Result<CommsActivation> {
    let restarted = restart_transcript_owner(rig, telegram)?;
    let channel = store::channel_by_name(&rig.pool, "native-transcript")
        .await?
        .context("stored transcript channel")?;
    restarted
        .operator_io()
        .context("restarted operator")?
        .start_channel(&channel)
        .await
        .map_err(sink_failure)?;
    Ok(restarted)
}

async fn transcript_delivery_row(rig: &Rig, session: Uuid, key: &str) -> Result<CommsMessage> {
    let id = gobby_comms::outbound::transcript::delivery_id(session, key);
    store::get_message(&rig.pool, id)
        .await?
        .with_context(|| format!("transcript delivery {key}"))
}

async fn make_transcript_due(rig: &Rig, id: Uuid, content: Option<&str>) -> Result<()> {
    let changed = rig
        .pool
        .get()
        .await?
        .execute(
            "UPDATE comms_messages SET content = COALESCE($2::text, content), \
         metadata_json = metadata_json || jsonb_build_object(\
             'transcript_retry_at', 0, 'transcript_lease_until', 0) \
         WHERE id = $1 AND status = 'failed'",
            &[&id, &content],
        )
        .await?;
    assert_eq!(changed, 1);
    Ok(())
}
