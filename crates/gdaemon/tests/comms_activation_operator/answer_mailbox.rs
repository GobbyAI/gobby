//! The answer ledger closes a mailbox row with its own statement, because `gobby-comms` has no
//! `gobby-agents` dependency. This row holds both to the same change.

use anyhow::{Context, Result};
use gobby_agents::messaging::mailbox::close_delivery_in;
use gobby_comms::answer_ledger::{AnswerTurns, HubAnswerLedger};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::{Rig, channel, memory_adapters};

/// The mailbox row without its identity and its delivery instant, and whether it has one.
async fn mailbox(rig: &Rig, id: Uuid) -> Result<(Value, bool)> {
    let row = rig
        .pool
        .get()
        .await?
        .query_one(
            "SELECT to_jsonb(m) - 'id' - 'delivered_at', delivered_at IS NOT NULL \
             FROM inter_session_messages m WHERE id = $1",
            &[&id],
        )
        .await?;
    Ok((row.try_get(0)?, row.try_get(1)?))
}

#[tokio::test]
async fn a_claimed_answer_leaves_the_mailbox_row_an_agent_delivery_leaves() -> Result<()> {
    let rig = Rig::new(memory_adapters::<1>(), None, Map::new()).await?;
    let project = rig.project().await?;
    let asker = rig.session(project, "active", "comms", None).await?;
    let channel = channel("answers");
    rig.seed_channel(&channel).await?;

    let (claimed, delivered) = (Uuid::new_v4(), Uuid::new_v4());
    let metadata = json!({
        "answer_delivery": "responder", "answer_attempt": 1, "answer_outcome": "pending",
    });
    let connection = rig.pool.get().await?;
    for id in [claimed, delivered] {
        connection
            .execute(
                "INSERT INTO comms_messages \
                   (id, channel_id, direction, content, platform_message_id, session_id, \
                    status, metadata_json) \
                 VALUES ($1, $2, 'inbound', 'yes', $3, $4, 'received', $5)",
                &[&id, &channel.id, &id.to_string(), &asker, &metadata],
            )
            .await
            .context("plant an answer")?;
        connection
            .execute(
                "INSERT INTO inter_session_messages \
                   (id, from_session, to_session, content, sent_at, message_type) \
                 VALUES ($1, $2, $2, 'yes', '2026-12-01T00:00:00Z', 'telegram_message')",
                &[&id, &asker],
            )
            .await
            .context("plant its mailbox row")?;
    }
    drop(connection);

    assert!(
        rig.pool
            .transaction(None, async |tx| close_delivery_in(tx, delivered).await)
            .await?,
        "the agents mailbox closes its open row"
    );
    assert!(
        HubAnswerLedger::new(rig.pool.clone(), rig.machine)
            .claim_answer(claimed, 1, "epoch-mine")
            .await?,
        "the ledger claims the pending answer"
    );

    let (row, closed) = mailbox(&rig, claimed).await?;
    assert!(closed, "the claim closes the answer's mailbox row");
    assert_eq!((row, closed), mailbox(&rig, delivered).await?);
    Ok(())
}
