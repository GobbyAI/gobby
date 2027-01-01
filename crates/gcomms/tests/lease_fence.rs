//! Communications writes run under the pool's lease: a daemon whose lease was superseded or
//! revoked changes no communications row, and the daemon that holds the lease still does.

#[path = "common/captures.rs"]
mod captures;
#[path = "common/hub.rs"]
mod hub;

use std::sync::Arc;

use anyhow::{Context, Result};
use gobby_comms::answer_ledger::{AnswerTurns, HubAnswerLedger, TurnOutcome};
use gobby_comms::inbound::{InboundIdentity, OperatorQuestionClaim, OperatorQuestionFeedback};
use gobby_comms::model::CommsIdentity;
use gobby_comms::store::{self, StoreError};
use gobby_comms::telegram_decisions::AnswerLedger;
use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_core::write_fence::WriteFence;
use hub::Fixture;
use serde_json::json;
use uuid::Uuid;

const DEPLOYMENT: &str = "comms-lease-fixture";

/// The machine of the planted session (`common/hub.rs`).
const MACHINE: Uuid = Uuid::from_u128(0x7c1d2e3f_0000_4000_8000_0000000000c2);

/// The rows each write below has something to change on.
struct Planted {
    session: Uuid,
    channel: Uuid,
    telegram_channel: Uuid,
    /// An identity with no linked session.
    identity: Uuid,
    /// A pending inbound operator row.
    pending: Uuid,
    /// Decision answers owed to the session, by outcome.
    pending_answer: Uuid,
    started_answer: Uuid,
    failed_answer: Uuid,
    /// An answered decision at generation 0.
    decision: Uuid,
}

/// The captured rows, an unlinked identity, a pending operator row and one its mailbox has
/// already delivered.
async fn plant(hub: &Fixture) -> Result<Planted> {
    let captures = hub.plant_captures().await?;
    let seeded = captures
        .iter()
        .find(|row| row["session_id"].is_string())
        .context("a captured row with a session")?;
    let telegram_channel = hub
        .client
        .query_one(
            "SELECT id FROM comms_channels \
             WHERE name = 'corpus-telegram' AND channel_type = 'telegram' AND enabled",
            &[],
        )
        .await
        .context("the enabled Telegram fixture channel")?
        .try_get("id")?;
    let planted = Planted {
        session: serde_json::from_value(seeded["session_id"].clone())?,
        channel: serde_json::from_value(seeded["channel_id"].clone())?,
        telegram_channel,
        identity: Uuid::new_v4(),
        pending: Uuid::new_v4(),
        pending_answer: Uuid::new_v4(),
        started_answer: Uuid::new_v4(),
        failed_answer: Uuid::new_v4(),
        decision: Uuid::new_v4(),
    };
    let answer = |outcome: &str| json!({"answer_delivery": "responder", "answer_outcome": outcome, "answer_attempt": 1});
    for (id, metadata) in [
        (planted.pending_answer, answer("pending")),
        (planted.started_answer, answer("started")),
        (planted.failed_answer, answer("failed")),
        (planted.decision, json!({"callback_state": "answered"})),
    ] {
        hub.client
            .execute(
                "INSERT INTO comms_messages \
                   (id, channel_id, direction, content, platform_message_id, status, \
                    metadata_json) \
                 VALUES ($1, $2, 'inbound', 'approve', $3, 'received', $4)",
                &[&id, &planted.channel, &id.to_string(), &metadata],
            )
            .await?;
        hub.client
            .execute(
                "INSERT INTO inter_session_messages \
                   (id, from_session, to_session, content, sent_at, message_type) \
                 VALUES ($1, $2, $2, 'approve', now(), 'telegram_message')",
                &[&id, &planted.session],
            )
            .await?;
    }
    hub.client
        .execute(
            "INSERT INTO comms_identities (id, channel_id, external_user_id, metadata_json) \
             VALUES ($1, $2, 'unlinked-user', '{}'::jsonb)",
            &[&planted.identity, &planted.channel],
        )
        .await?;
    let delivered = Uuid::new_v4();
    for id in [planted.pending, delivered] {
        hub.client
            .execute(
                "INSERT INTO comms_messages \
                   (id, channel_id, direction, content, content_type, platform_message_id, \
                    created_at, status, metadata_json) \
                 VALUES ($1, $2, 'inbound', 'operator text', 'text', $3, now(), 'received', $4)",
                &[
                    &id,
                    &planted.channel,
                    &id.to_string(),
                    &json!({"chat_id": "42", "operator_pending": true}),
                ],
            )
            .await?;
    }
    hub.client
        .execute(
            "INSERT INTO inter_session_messages \
               (id, from_session, to_session, content, sent_at, message_type) \
             VALUES ($1, $2, $2, 'operator text', now(), 'telegram_message')",
            &[&delivered, &planted.session],
        )
        .await?;
    hub.client
        .execute(
            "INSERT INTO deployment_runtime \
               (deployment_token, fencing_epoch, grant_signing_secret) \
             VALUES ($1, 1, 'synthetic')",
            &[&DEPLOYMENT],
        )
        .await?;
    Ok(planted)
}

/// Every row a communications write can change, whole.
async fn stored(hub: &Fixture) -> Result<Vec<String>> {
    Ok(hub
        .client
        .query(
            "SELECT 'channel ' || to_jsonb(c)::text FROM comms_channels c \
             UNION ALL \
             SELECT 'identity ' || to_jsonb(i)::text FROM comms_identities i \
             UNION ALL \
             SELECT 'message ' || to_jsonb(m)::text FROM comms_messages m \
             ORDER BY 1",
            &[],
        )
        .await?
        .iter()
        .map(|row| row.get(0))
        .collect())
}

fn is_stale<T>(result: &Result<T, StoreError>) -> bool {
    matches!(
        result,
        Err(StoreError::Transaction(TransactionError::Stale(_)))
    )
}

/// `write` is refused with nothing changed after a successor raised the epoch, and after the
/// pool's own authority was revoked. Under the current epoch it changes a row.
async fn writes_only_under_the_lease(
    write: impl AsyncFn(&Arc<Pool>, &Planted) -> Result<(), StoreError>,
) -> Result<()> {
    let Some(hub) = Fixture::open().await? else {
        return Ok(());
    };
    let planted = plant(&hub).await?;
    let before = stored(&hub).await?;

    hub.pool.rebind_fence(WriteFence::new(DEPLOYMENT, 1));
    hub.client
        .execute(
            "UPDATE deployment_runtime SET fencing_epoch = 2 WHERE deployment_token = $1",
            &[&DEPLOYMENT],
        )
        .await?;
    let superseded = write(&hub.pool, &planted).await;
    assert_eq!(
        stored(&hub).await?,
        before,
        "a superseded lease changed a row"
    );
    assert!(is_stale(&superseded), "superseded: {superseded:?}");

    hub.pool.revoke_fence();
    let revoked = write(&hub.pool, &planted).await;
    assert_eq!(stored(&hub).await?, before, "a revoked lease changed a row");
    assert!(is_stale(&revoked), "revoked: {revoked:?}");

    hub.pool.rebind_fence(WriteFence::new(DEPLOYMENT, 2));
    write(&hub.pool, &planted).await?;
    assert_ne!(
        stored(&hub).await?,
        before,
        "the current lease writes its row"
    );
    Ok(())
}

/// [`writes_only_under_the_lease`] over the answer ledger of the planted session's machine.
async fn ledger_writes_only_under_the_lease(
    write: impl AsyncFn(&HubAnswerLedger, &Planted) -> Result<(), StoreError>,
) -> Result<()> {
    writes_only_under_the_lease(async |pool, planted| {
        write(&HubAnswerLedger::new(Arc::clone(pool), MACHINE), planted).await
    })
    .await
}

#[tokio::test]
async fn an_answer_is_claimed_only_under_the_lease() -> Result<()> {
    ledger_writes_only_under_the_lease(async |ledger, planted| {
        ledger
            .claim_answer(planted.pending_answer, 1, "mine")
            .await
            .map(drop)
    })
    .await
}

#[tokio::test]
async fn an_answer_is_blocked_only_under_the_lease() -> Result<()> {
    ledger_writes_only_under_the_lease(async |ledger, planted| {
        ledger
            .block_answer(planted.pending_answer, 1)
            .await
            .map(drop)
    })
    .await
}

#[tokio::test]
async fn an_answer_is_settled_only_under_the_lease() -> Result<()> {
    ledger_writes_only_under_the_lease(async |ledger, planted| {
        ledger
            .settle_answer(planted.started_answer, 1, TurnOutcome::Delivered)
            .await
            .map(drop)
    })
    .await
}

#[tokio::test]
async fn an_answer_is_retried_only_under_the_lease() -> Result<()> {
    ledger_writes_only_under_the_lease(async |ledger, planted| {
        ledger
            .consume_retry(planted.failed_answer, 1, "42")
            .await
            .map(drop)
    })
    .await
}

#[tokio::test]
async fn answers_are_swept_only_under_the_lease() -> Result<()> {
    ledger_writes_only_under_the_lease(async |ledger, _| {
        ledger.sweep_in_doubt_answers("mine").await.map(drop)
    })
    .await
}

#[tokio::test]
async fn a_shown_status_is_recorded_only_under_the_lease() -> Result<()> {
    ledger_writes_only_under_the_lease(async |ledger, planted| {
        ledger
            .mark_status_shown(planted.failed_answer, "1:failed")
            .await
    })
    .await
}

#[tokio::test]
async fn an_answered_generation_advances_only_under_the_lease() -> Result<()> {
    ledger_writes_only_under_the_lease(async |ledger, planted| {
        ledger
            .advance_answered_generation(planted.decision, 0)
            .await
            .map(drop)
    })
    .await
}

#[tokio::test]
async fn an_inbound_identity_is_stored_only_under_the_lease() -> Result<()> {
    writes_only_under_the_lease(async |pool, planted| {
        let inbound = InboundIdentity {
            identity: CommsIdentity {
                id: Uuid::new_v4(),
                channel_id: planted.channel,
                external_user_id: "new-user".into(),
                external_username: None,
                session_id: Some(planted.session),
            },
            metadata: serde_json::Map::new(),
        };
        store::upsert_inbound_identity(pool, inbound, true)
            .await
            .map(drop)
    })
    .await
}

#[tokio::test]
async fn an_identity_is_linked_only_under_the_lease() -> Result<()> {
    writes_only_under_the_lease(async |pool, planted| {
        let identity = planted.identity.to_string();
        store::set_identity_session(pool, &identity, Some(planted.session)).await
    })
    .await
}

#[tokio::test]
async fn a_telegram_target_is_set_only_under_the_lease() -> Result<()> {
    writes_only_under_the_lease(async |pool, planted| {
        let targets = store::set_telegram_agent_target(
            pool,
            planted.telegram_channel,
            "dm:42",
            Some(planted.session),
            None,
            &[planted.session],
        )
        .await?;
        assert_eq!(targets["dm:42"], json!(planted.session));
        Ok(())
    })
    .await
}

#[tokio::test]
async fn a_telegram_target_is_cleared_only_under_the_lease() -> Result<()> {
    writes_only_under_the_lease(async |pool, planted| {
        let targets = store::set_telegram_agent_target(
            pool,
            planted.telegram_channel,
            "dm:42",
            None,
            None,
            &[planted.session],
        )
        .await?;
        assert!(
            targets
                .as_object()
                .is_some_and(|map| !map.contains_key("dm:42"))
        );
        Ok(())
    })
    .await
}

#[tokio::test]
async fn delivered_operator_rows_are_settled_only_under_the_lease() -> Result<()> {
    writes_only_under_the_lease(async |pool, planted| {
        store::recover_operator_messages(pool, planted.channel)
            .await
            .map(drop)
    })
    .await
}

#[tokio::test]
async fn an_operator_row_is_completed_only_under_the_lease() -> Result<()> {
    writes_only_under_the_lease(async |pool, planted| {
        store::complete_operator_message(pool, planted.pending, planted.session).await
    })
    .await
}

#[tokio::test]
async fn an_operator_question_is_claimed_only_under_the_lease() -> Result<()> {
    writes_only_under_the_lease(async |pool, planted| {
        let claim = OperatorQuestionClaim::Terminal {
            message_id: planted.pending,
            channel_id: planted.channel,
            chat_id: "42".into(),
            thread_id: None,
            session_id: planted.session,
            feedback: OperatorQuestionFeedback::None,
        };
        store::claim_operator_question(pool, &claim).await.map(drop)
    })
    .await
}

#[tokio::test]
async fn an_offline_notice_is_claimed_only_under_the_lease() -> Result<()> {
    writes_only_under_the_lease(async |pool, planted| {
        store::claim_offline_notice(pool, planted.channel, "dm:42", planted.pending)
            .await
            .map(drop)
    })
    .await
}
