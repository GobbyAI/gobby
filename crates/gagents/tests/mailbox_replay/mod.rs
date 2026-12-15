use std::sync::Arc;

use anyhow::{Result, anyhow};
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::postgres_pool::Pool;
use gobby_sessions::events::StatusEffects;
use gobby_sessions::mutate::{StatusSink, update_status_in};
use serde_json::{Value, json};
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};
use uuid::Uuid;

use super::{Fixture, Mailbox, Message, RecordingWake};

#[tokio::test]
async fn committed_parked_status_replays_fanout_once_per_transition() -> Result<()> {
    let fixture = Fixture::open().await?;
    let message = fixture.message().await?;
    for target in ["project", "global"] {
        seed_message(
            &fixture,
            &message,
            json!({
                "wake_requested": true,
                "broadcast_id": Uuid::new_v4().to_string(),
                "broadcast": {"target": target, "target_id": null, "selector": target},
            }),
            false,
        )
        .await?;
    }
    let recipient = message.to_session;
    let pool = Arc::new(fixture.pool);
    let mailbox = test_mailbox(&pool);
    assert_eq!(mailbox.pending_wakes(recipient).await?.len(), 2);

    let mut wakes = Vec::new();
    for status in ["paused", "waiting", "idle"] {
        let effects = committed_status(&pool, recipient, status).await?;
        mailbox
            .replay_committed_status(&effects, async |session| {
                let committed: String = fixture
                    .client
                    .query_one("SELECT status FROM sessions WHERE id = $1", &[&session])
                    .await
                    .map_err(DomainError::internal)?
                    .get(0);
                wakes.push((session, committed));
                Ok(())
            })
            .await?;
    }
    assert_eq!(
        wakes,
        ["paused", "waiting", "idle"].map(|status| (recipient, status.to_owned())),
        "each committed parked status should make one wake attempt for the fanout recipient",
    );
    assert_eq!(mailbox.pending_wakes(recipient).await?.len(), 2);
    Ok(())
}

#[tokio::test]
async fn replay_skips_ineligible_messages_and_status_effects() -> Result<()> {
    let fixture = Fixture::open().await?;
    let mut message = fixture.message().await?;
    let recipient = message.to_session;
    seed_message(&fixture, &message, json!({"wake_requested": true}), true).await?;
    seed_message(&fixture, &message, json!({"wake_requested": false}), false).await?;
    std::mem::swap(&mut message.from_session, &mut message.to_session);
    seed_message(&fixture, &message, json!({"wake_requested": true}), false).await?;
    let pool = Arc::new(fixture.pool);
    let mut wakes = Vec::new();
    let mailbox = test_mailbox(&pool);
    for (session, status) in [
        (recipient, "paused"),
        (message.to_session, "active"),
        (message.to_session, "active"),
    ] {
        let effects = committed_status(&pool, session, status).await?;
        mailbox
            .replay_committed_status(&effects, async |recipient| {
                wakes.push(recipient);
                Ok(())
            })
            .await?;
    }
    assert!(wakes.is_empty());
    Ok(())
}

#[tokio::test]
async fn rolled_back_status_has_no_effect_to_replay() -> Result<()> {
    let fixture = Fixture::open().await?;
    let message = fixture.message().await?;
    let (sink, mut effects) = record_effects();
    let result = fixture
        .pool
        .transaction(None, async |tx| -> Result<()> {
            update_status_in(tx, message.to_session, "waiting", None, Arc::clone(&sink)).await?;
            assert!(effects.try_recv().is_err());
            Err(anyhow!("fixture rollback"))
        })
        .await;
    assert_eq!(result.unwrap_err().to_string(), "fixture rollback");
    assert!(effects.try_recv().is_err());
    Ok(())
}

#[tokio::test]
async fn replay_failure_preserves_the_committed_status_and_queued_wake() -> Result<()> {
    let fixture = Fixture::open().await?;
    let message = fixture.message().await?;
    let recipient = message.to_session;
    seed_message(&fixture, &message, json!({"wake_requested": true}), false).await?;
    let pool = Arc::new(fixture.pool);
    let effects = committed_status(&pool, recipient, "waiting").await?;
    let mailbox = test_mailbox(&pool);
    let result = mailbox
        .replay_committed_status(&effects, async |_| {
            Err(DomainError::new(
                DomainErrorClass::Unavailable,
                "fixture wake unavailable",
            ))
        })
        .await;
    assert_eq!(
        result,
        Err(DomainError::new(
            DomainErrorClass::Unavailable,
            "fixture wake unavailable"
        )),
    );
    let status: String = fixture
        .client
        .query_one("SELECT status FROM sessions WHERE id = $1", &[&recipient])
        .await?
        .get(0);
    assert_eq!(status, "waiting");
    assert_eq!(mailbox.pending_wakes(recipient).await?.len(), 1);
    Ok(())
}

#[tokio::test]
async fn superseded_parked_transition_leaves_the_wake_queued() -> Result<()> {
    let fixture = Fixture::open().await?;
    let message = fixture.message().await?;
    let recipient = message.to_session;
    seed_message(&fixture, &message, json!({"wake_requested": true}), false).await?;
    let pool = Arc::new(fixture.pool);
    let parked = committed_status(&pool, recipient, "waiting").await?;
    committed_status(&pool, recipient, "active").await?;

    let mailbox = test_mailbox(&pool);
    let mut wakes = Vec::new();
    mailbox
        .replay_committed_status(&parked, async |recipient| {
            wakes.push(recipient);
            Ok(())
        })
        .await?;
    assert!(wakes.is_empty());
    assert_eq!(mailbox.pending_wakes(recipient).await?.len(), 1);
    Ok(())
}

fn test_mailbox(pool: &Arc<Pool>) -> Mailbox {
    let wake = RecordingWake::new(Arc::clone(pool), vec![], false);
    Mailbox::new(Arc::clone(pool), wake)
}

fn record_effects() -> (StatusSink, UnboundedReceiver<StatusEffects>) {
    let (sender, reader) = unbounded_channel();
    let sink: StatusSink = Arc::new(move |effects| sender.send(effects).expect("fixture is open"));
    (sink, reader)
}

async fn committed_status(pool: &Pool, session: Uuid, status: &str) -> Result<StatusEffects> {
    let (sink, mut effects) = record_effects();
    pool.transaction(None, async |tx| -> Result<()> {
        update_status_in(tx, session, status, None, Arc::clone(&sink)).await?;
        assert!(effects.try_recv().is_err(), "status effect preceded commit");
        Ok(())
    })
    .await?;
    Ok(effects.try_recv()?)
}

async fn seed_message(
    fixture: &Fixture,
    message: &Message,
    metadata: Value,
    delivered: bool,
) -> Result<()> {
    fixture
        .client
        .execute(
            "INSERT INTO inter_session_messages
             (id, from_session, to_session, content, priority, sent_at,
              message_type, metadata_json, delivered_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
            &[
                &Uuid::new_v4(),
                &message.from_session,
                &message.to_session,
                &message.content,
                &message.priority,
                &message.sent_at,
                &message.message_type,
                &metadata,
                &delivered.then_some(message.sent_at),
            ],
        )
        .await?;
    Ok(())
}
