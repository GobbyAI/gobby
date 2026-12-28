use anyhow::{Context, Result};
use gobby_comms::model::CommsMessage;
use gobby_comms::outbound::insert_outbound;
use gobby_comms::outbound::transcript::{
    PartProgress, RenderManifest, Reservation, checkpoint_part, delivery_id, expire_waiting,
    finish_parts, release, renew_parts, reserve, retryable,
};
use gobby_comms::store;
use gobby_core::write_fence::WriteFence;
use serde_json::json;
use uuid::{Uuid, uuid};

use super::{DEPLOYMENT, Fixture, MACHINE, PROJECT, channel, pending};

const SESSION: Uuid = uuid!("00000000-0000-0000-0000-000000000041");
const TURN_ID: Uuid = uuid!("7c835590-829a-54ee-b031-e31b92f1effe");
const FIRST_BLOCK_ID: Uuid = uuid!("d3e7de46-fb7a-5998-94b3-97e3dccaa2db");
const TWO_PARTS: RenderManifest = RenderManifest {
    digest: [42; 32],
    part_count: 2,
};

#[test]
fn delivery_ids_match_the_python_url_namespace() {
    assert_eq!(delivery_id(SESSION, "turn-1"), TURN_ID);
    assert_eq!(delivery_id(SESSION, "turn-1#0"), FIRST_BLOCK_ID);
}

#[tokio::test]
async fn replay_reads_existing_python_delivery_and_refuses_changed_content() -> Result<()> {
    let Some(db) = Fixture::open().await? else {
        return Ok(());
    };
    let reply = seed_reply(&db).await?;
    for (status, attempt, sent_id) in [
        ("pending", 1, None),
        ("failed", 0, None),
        ("failed", 2, None),
        ("sent", 1, Some("921")),
    ] {
        let mut stored = reply.clone();
        stored.platform_message_id = sent_id.map(str::to_owned);
        stored.status = status.to_owned();
        stored.metadata_json["transcript_delivery_attempt"] = json!(attempt);
        stored.metadata_json["transcript_lease_until"] = json!(4_102_444_800.0);
        stored.metadata_json["transcript_retry_at"] = json!(4_102_444_800.0);
        insert_outbound(&db.pool, &stored, None).await?;

        let existing = reserve(&db.pool, &reply).await?;
        let Reservation::Existing(existing) = existing else {
            anyhow::bail!("the Python {status} row must replay without reserving: {existing:?}");
        };
        assert_eq!(existing.id, TURN_ID);
        assert_eq!(existing.status, status);
        assert_eq!(existing.platform_message_id.as_deref(), sent_id);
        assert_eq!(
            existing.metadata_json["transcript_delivery_attempt"],
            attempt
        );

        let mut changed = reply.clone();
        changed.content.push('!');
        assert!(matches!(
            reserve(&db.pool, &changed).await?,
            Reservation::ContentChanged
        ));
        db.client
            .execute("DELETE FROM comms_messages WHERE id = $1", &[&TURN_ID])
            .await?;
    }
    Ok(())
}

#[tokio::test]
async fn an_expired_lease_has_one_winner_and_a_released_attempt_gets_a_new_claim() -> Result<()> {
    let Some(db) = Fixture::open().await? else {
        return Ok(());
    };
    let reply = seed_reply(&db).await?;
    let mut expired = reply.clone();
    expired.metadata_json["transcript_delivery_attempt"] = json!(1);
    expired.metadata_json["transcript_lease_until"] = json!(0.0);
    insert_outbound(&db.pool, &expired, None).await?;

    let (one, two) = tokio::join!(reserve(&db.pool, &reply), reserve(&db.pool, &reply));
    let (winner, peer) = match (one?, two?) {
        (Reservation::Acquired(winner, claim), Reservation::Existing(peer))
        | (Reservation::Existing(peer), Reservation::Acquired(winner, claim)) => {
            ((winner, claim), peer)
        }
        result => anyhow::bail!("one caller must reclaim the expired lease: {result:?}"),
    };
    let (winner, old_claim) = winner;
    assert_eq!(winner.metadata_json["transcript_delivery_attempt"], 2);
    assert_eq!(
        winner.metadata_json["transcript_claim_id"],
        json!(old_claim)
    );
    assert_eq!(peer.id, winner.id);
    assert!(release(&db.pool, winner.id, old_claim).await?);

    let resumed = reserve(&db.pool, &reply).await?;
    let Reservation::Acquired(resumed, new_claim) = resumed else {
        anyhow::bail!("a pre-invocation release must permit another claim: {resumed:?}");
    };
    assert_eq!(resumed.metadata_json["transcript_delivery_attempt"], 2);
    assert_eq!(
        resumed.metadata_json["transcript_claim_id"],
        json!(new_claim)
    );
    assert_ne!(new_claim, old_claim);
    assert!(!release(&db.pool, winner.id, old_claim).await?);
    Ok(())
}

#[tokio::test]
async fn confirmed_parts_survive_reclaim_and_finish_with_the_original_root() -> Result<()> {
    let Some(db) = Fixture::open().await? else {
        return Ok(());
    };
    let reply = seed_reply(&db).await?;
    let Reservation::Acquired(row, claim) = reserve(&db.pool, &reply).await? else {
        anyhow::bail!("fresh delivery was not claimed");
    };
    assert_eq!(
        renew_parts(&db.pool, &row, claim, TWO_PARTS).await?,
        PartProgress::Ready { confirmed: 0 },
        "a new manifest authorizes the first part"
    );
    assert!(!checkpoint_part(&db.pool, &row, claim, 1, "802").await?);
    assert!(checkpoint_part(&db.pool, &row, claim, 0, "801").await?);
    assert!(!finish_parts(&db.pool, &row, claim).await?);
    let stored = store::get_message(&db.pool, row.id)
        .await?
        .context("pending row after the first checkpoint")?;
    assert_eq!(stored.status, "pending");
    assert_eq!(stored.metadata_json["platform_message_ids"], json!(["801"]));

    // Expire the old lease without waiting for wall-clock time.
    db.client
        .execute(
            "UPDATE comms_messages SET metadata_json = metadata_json || \
             '{\"transcript_lease_until\":0}'::jsonb WHERE id = $1",
            &[&row.id],
        )
        .await?;
    let Reservation::Acquired(resumed, next_claim) = reserve(&db.pool, &reply).await? else {
        anyhow::bail!("expired delivery was not reclaimed");
    };
    assert_eq!(
        renew_parts(&db.pool, &resumed, next_claim, TWO_PARTS).await?,
        PartProgress::Ready { confirmed: 1 }
    );
    assert!(!checkpoint_part(&db.pool, &row, claim, 1, "999").await?);
    assert!(!finish_parts(&db.pool, &row, claim).await?);
    assert!(checkpoint_part(&db.pool, &resumed, next_claim, 1, "802").await?);
    assert!(finish_parts(&db.pool, &resumed, next_claim).await?);

    let sent = store::get_message(&db.pool, row.id)
        .await?
        .context("finished delivery")?;
    assert_eq!(sent.status, "sent");
    assert_eq!(sent.platform_message_id.as_deref(), Some("801"));
    assert_eq!(
        sent.metadata_json["platform_message_ids"],
        json!(["801", "802"])
    );
    assert!(matches!(
        reserve(&db.pool, &reply).await?,
        Reservation::Existing(_)
    ));
    Ok(())
}

#[tokio::test]
async fn checkpoint_requires_current_claim_route_and_uncancelled_row() -> Result<()> {
    let Some(db) = Fixture::open().await? else {
        return Ok(());
    };
    let reply = seed_reply(&db).await?;
    let Reservation::Acquired(row, claim) = reserve(&db.pool, &reply).await? else {
        anyhow::bail!("fresh delivery was not claimed");
    };
    assert!(release(&db.pool, row.id, claim).await?);
    let Reservation::Acquired(resumed, next_claim) = reserve(&db.pool, &reply).await? else {
        anyhow::bail!("released delivery was not reclaimed");
    };
    assert_eq!(
        row.metadata_json["transcript_delivery_attempt"],
        resumed.metadata_json["transcript_delivery_attempt"]
    );
    assert_eq!(
        renew_parts(&db.pool, &row, claim, TWO_PARTS).await?,
        PartProgress::Unavailable
    );
    let mut wrong_route = resumed.clone();
    wrong_route.metadata_json["platform_destination"] = json!("999");
    assert_eq!(
        renew_parts(&db.pool, &wrong_route, next_claim, TWO_PARTS).await?,
        PartProgress::Unavailable
    );
    assert_eq!(
        renew_parts(&db.pool, &resumed, next_claim, TWO_PARTS).await?,
        PartProgress::Ready { confirmed: 0 },
        "the replacement claim owns the same numbered attempt"
    );
    assert!(!checkpoint_part(&db.pool, &row, claim, 0, "999").await?);
    assert!(!checkpoint_part(&db.pool, &wrong_route, next_claim, 0, "999").await?);
    assert!(checkpoint_part(&db.pool, &resumed, next_claim, 0, "801").await?);

    store::cancel_transcript_messages(&db.pool, SESSION).await?;
    assert!(!checkpoint_part(&db.pool, &resumed, next_claim, 1, "802").await?);
    assert!(!finish_parts(&db.pool, &resumed, next_claim).await?);
    let cancelled = store::get_message(&db.pool, row.id)
        .await?
        .context("cancelled row after late checkpoint")?;
    assert_eq!(cancelled.status, "cancelled");
    assert_eq!(
        cancelled.metadata_json["platform_message_ids"],
        json!(["801"])
    );
    Ok(())
}

#[tokio::test]
async fn an_equal_length_render_cannot_reuse_another_manifest_prefix() -> Result<()> {
    let Some(db) = Fixture::open().await? else {
        return Ok(());
    };
    let reply = seed_reply(&db).await?;
    let Reservation::Acquired(row, claim) = reserve(&db.pool, &reply).await? else {
        anyhow::bail!("fresh delivery was not claimed");
    };
    let different_render = RenderManifest {
        digest: [43; 32],
        ..TWO_PARTS
    };
    assert_eq!(
        renew_parts(&db.pool, &row, claim, TWO_PARTS).await?,
        PartProgress::Ready { confirmed: 0 },
        "the original manifest authorizes part one"
    );
    assert_eq!(
        renew_parts(&db.pool, &row, claim, different_render).await?,
        PartProgress::Ready { confirmed: 0 },
        "a changed render is allowed before any part is confirmed"
    );
    assert_eq!(
        renew_parts(&db.pool, &row, claim, TWO_PARTS).await?,
        PartProgress::Ready { confirmed: 0 },
        "the original render can be restored before the first checkpoint"
    );
    assert!(checkpoint_part(&db.pool, &row, claim, 0, "801").await?);
    assert_eq!(
        renew_parts(&db.pool, &row, claim, different_render).await?,
        PartProgress::Incompatible
    );
    let stored = store::get_message(&db.pool, row.id)
        .await?
        .context("row after changed manifest")?;
    assert_eq!(stored.metadata_json["platform_message_ids"], json!(["801"]));
    Ok(())
}

#[tokio::test]
async fn an_unverifiable_legacy_prefix_cannot_be_admitted() -> Result<()> {
    let Some(db) = Fixture::open().await? else {
        return Ok(());
    };
    let reply = seed_reply(&db).await?;
    let mut legacy = reply.clone();
    legacy.status = "failed".into();
    legacy.platform_message_id = Some("801".into());
    legacy.metadata_json["transcript_delivery_attempt"] = json!(1);
    legacy.metadata_json["transcript_retry_at"] = json!(0);
    legacy.metadata_json["platform_message_ids"] = json!(["801"]);
    insert_outbound(&db.pool, &legacy, None).await?;

    let Reservation::Acquired(row, claim) = reserve(&db.pool, &reply).await? else {
        anyhow::bail!("due legacy delivery was not claimed");
    };
    assert_eq!(
        renew_parts(&db.pool, &row, claim, TWO_PARTS).await?,
        PartProgress::Incompatible,
        "a legacy prefix cannot authorize any part of a new manifest"
    );
    let stored = store::get_message(&db.pool, row.id)
        .await?
        .context("legacy row after refused manifest")?;
    assert_eq!(stored.platform_message_id.as_deref(), Some("801"));
    assert_eq!(stored.metadata_json["platform_message_ids"], json!(["801"]));
    Ok(())
}

#[tokio::test]
async fn missing_predecessors_do_not_fill_the_retry_batch() -> Result<()> {
    let Some(db) = Fixture::open().await? else {
        return Ok(());
    };
    let mut reply = seed_reply(&db).await?;
    for number in 1..=12 {
        let mut waiting = reply.clone();
        waiting.id = Uuid::from_u128(number);
        waiting.created_at -= chrono::Duration::seconds(1);
        waiting.status = "failed".to_owned();
        waiting.metadata_json["transcript_message_id"] = json!(format!("earlier-{number}"));
        waiting.metadata_json["transcript_turn_id"] = json!(format!("earlier-{number}"));
        waiting.metadata_json["transcript_block_index"] = json!(1);
        waiting.metadata_json["transcript_delivery_attempt"] = json!(0);
        waiting.metadata_json["transcript_retry_at"] = json!(0.0);
        plant_at(&db, &waiting).await?;
    }
    reply.status = "failed".to_owned();
    reply.metadata_json["transcript_delivery_attempt"] = json!(0);
    reply.metadata_json["transcript_retry_at"] = json!(0.0);
    plant_at(&db, &reply).await?;

    let ready = retryable(&db.pool, SESSION).await?;
    assert_eq!(
        ready.iter().map(|row| row.id).collect::<Vec<_>>(),
        [TURN_ID]
    );
    Ok(())
}

#[tokio::test]
async fn an_unavailable_channel_does_not_leave_a_waiting_reply_forever() -> Result<()> {
    let Some(db) = Fixture::open().await? else {
        return Ok(());
    };
    let mut reply = seed_reply(&db).await?;
    db.client
        .execute(
            "UPDATE comms_channels SET enabled = false WHERE id = $1",
            &[&reply.channel_id],
        )
        .await?;
    reply.created_at -= chrono::Duration::hours(25);
    reply.status = "failed".to_owned();
    reply.metadata_json["transcript_delivery_attempt"] = json!(1);
    reply.metadata_json["transcript_retry_at"] = json!(4_102_444_800.0);
    plant_at(&db, &reply).await?;
    let mut young = reply.clone();
    young.id = Uuid::from_u128(40);
    young.created_at += chrono::Duration::hours(2);
    young.metadata_json["transcript_message_id"] = json!("young-turn");
    young.metadata_json["transcript_turn_id"] = json!("young-turn");
    plant_at(&db, &young).await?;
    let mut active = reply.clone();
    active.id = Uuid::from_u128(41);
    active.status = "pending".to_owned();
    active.metadata_json["transcript_message_id"] = json!("leased-turn");
    active.metadata_json["transcript_turn_id"] = json!("leased-turn");
    active.metadata_json["transcript_lease_until"] = json!(4_102_444_800.0);
    plant_at(&db, &active).await?;

    let expired = expire_waiting(&db.pool, SESSION).await?;
    assert_eq!(expired, 1);
    let stored = store::get_message(&db.pool, TURN_ID)
        .await?
        .context("expired deliveries remain readable")?;
    assert_eq!(stored.status, "failed");
    assert_eq!(stored.metadata_json["transcript_delivery_attempt"], 3);
    assert_eq!(
        stored.error.as_deref(),
        Some("Transcript delivery expired while waiting")
    );
    for control in [&young, &active] {
        let stored = store::get_message(&db.pool, control.id)
            .await?
            .context("the control remains in the ledger")?;
        assert_eq!(stored.status, control.status);
        assert_eq!(stored.metadata_json, control.metadata_json);
        assert_eq!(stored.error, control.error);
    }
    assert!(retryable(&db.pool, SESSION).await?.is_empty());
    Ok(())
}

async fn plant_at(db: &Fixture, message: &CommsMessage) -> Result<()> {
    insert_outbound(&db.pool, message, None).await?;
    db.client
        .execute(
            "UPDATE comms_messages SET created_at = $2 WHERE id = $1",
            &[&message.id, &message.created_at],
        )
        .await?;
    Ok(())
}

async fn seed_reply(db: &Fixture) -> Result<CommsMessage> {
    db.plant_captures().await?;
    db.client
        .execute(
            "INSERT INTO deployment_runtime \
             (deployment_token, fencing_epoch, grant_signing_secret) VALUES ($1, 1, 'synthetic')",
            &[&DEPLOYMENT],
        )
        .await?;
    db.pool.rebind_fence(WriteFence::new(DEPLOYMENT, 1));
    let channel = channel("telegram", serde_json::Map::new());
    db.client
        .execute(
            "INSERT INTO comms_channels (id, channel_type, name) VALUES ($1, $2, $3)",
            &[&channel.id, &channel.channel_type, &channel.name],
        )
        .await?;
    let project = Uuid::parse_str(PROJECT).context("fixture project ID")?;
    db.client
        .execute(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id) \
                VALUES ($1, 'native-transcript-ledger', $2, 'comms', $3)",
            &[&SESSION, &MACHINE, &project],
        )
        .await?;
    let mut message = pending(&channel);
    message.id = TURN_ID;
    message.content_type = "text".to_owned();
    message.session_id = Some(SESSION);
    message.metadata_json = json!({
        "platform_destination": "40041",
        "transcript_message_id": "turn-1",
        "transcript_turn_id": "turn-1",
        "transcript_block_index": 0,
    });
    Ok(message)
}
