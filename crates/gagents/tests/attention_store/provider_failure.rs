use gobby_agents::turn::{
    TurnDisposition,
    end_turn::end_turn,
    provider_failure::{ProviderFailure, block_provider_failure, record_provider_failure},
};
use uuid::Uuid;

use super::{
    Fixture, Result, TransitionReason, Value, WaitKind, begin_turn, enter_wait, evidence,
    fixture_pool, json, seed_session, status_sink, stored_turn,
};

const RETRYABLE: ProviderFailure<'static> = ProviderFailure {
    error_type: "synthetic_failure",
    message: "synthetic failure notice",
    retryable: true,
    max_resumes: 1,
};

const NONRETRYABLE: ProviderFailure<'static> = ProviderFailure {
    retryable: false,
    ..RETRYABLE
};

async fn attention_row(fixture: &Fixture, session: Uuid) -> Result<Value> {
    Ok(fixture
        .client
        .query_one(
            "SELECT to_jsonb(attention_states) FROM attention_states WHERE entry_id = $1",
            &[&format!("session:{session}")],
        )
        .await?
        .try_get(0)?)
}

#[tokio::test]
async fn explicit_provider_failure_block_opens_one_episode_without_side_effects() -> Result<()> {
    let fixture = Fixture::open().await?;
    let pool = fixture_pool(fixture.database.url())?;
    let session = seed_session(&fixture, "paused").await?;
    let failure = record_provider_failure(
        &pool,
        session,
        RETRYABLE,
        evidence("first", 10),
        status_sink(),
    )
    .await?;
    let before = attention_row(&fixture, session).await?;
    assert!(before["state"].is_null());

    assert!(
        block_provider_failure(&pool, session, failure.generation, 1).await?,
        "the current terminal provider failure opens an attention episode"
    );
    let blocked = attention_row(&fixture, session).await?;
    assert_eq!(blocked["state"], "blocked");
    assert_eq!(blocked["kind"], "non_actionable");
    assert_eq!(blocked["reason"], "provider_error");
    assert_eq!(
        blocked["fingerprint"],
        format!("provider_error:{}:1", failure.generation)
    );
    assert_ne!(blocked["attention_id"], before["attention_id"]);
    assert_eq!(blocked["payload"]["error_type"], RETRYABLE.error_type);
    assert_eq!(blocked["payload"]["message"], RETRYABLE.message);
    assert_eq!(
        blocked["payload"]["turn_lifecycle"],
        before["payload"]["turn_lifecycle"]
    );

    fixture
        .client
        .execute(
            "UPDATE attention_states SET seen_at = now() WHERE entry_id = $1",
            &[&format!("session:{session}")],
        )
        .await?;
    let seen = attention_row(&fixture, session).await?;
    assert!(!block_provider_failure(&pool, session, failure.generation, 1).await?);
    assert_eq!(attention_row(&fixture, session).await?, seen);
    assert_eq!(stored_turn(&fixture, session).await?.0, "paused");
    assert_eq!(fixture.store.snapshot().await?.seq, 0);
    assert!(fixture.drain_events().is_empty());
    Ok(())
}

#[tokio::test]
async fn explicit_provider_failure_block_refuses_absent_or_mismatched_failure() -> Result<()> {
    let fixture = Fixture::open().await?;
    let pool = fixture_pool(fixture.database.url())?;
    let session = seed_session(&fixture, "idle").await?;
    assert!(!block_provider_failure(&pool, session, 0, 1).await?);
    let row = fixture
        .client
        .query_opt(
            "SELECT 1 FROM attention_states WHERE entry_id = $1",
            &[&format!("session:{session}")],
        )
        .await?;
    assert!(row.is_none());

    let first = begin_turn(&pool, session, evidence("first", 10), status_sink()).await?;
    let open = attention_row(&fixture, session).await?;
    assert!(!block_provider_failure(&pool, session, first.generation, 1).await?);
    assert_eq!(attention_row(&fixture, session).await?, open);
    let failure = record_provider_failure(
        &pool,
        session,
        RETRYABLE,
        evidence("first", 11),
        status_sink(),
    )
    .await?;
    let terminal = attention_row(&fixture, session).await?;
    assert!(!block_provider_failure(&pool, session, failure.generation - 1, 1).await?);
    assert!(!block_provider_failure(&pool, session, failure.generation, 2).await?);
    assert_eq!(attention_row(&fixture, session).await?, terminal);

    let next = begin_turn(&pool, session, evidence("second", 20), status_sink()).await?;
    let open_again = attention_row(&fixture, session).await?;
    assert_eq!(
        open_again["payload"]["turn_lifecycle"]["provider_error"]["attempts"],
        1
    );
    assert!(!block_provider_failure(&pool, session, next.generation, 1).await?);
    assert_eq!(attention_row(&fixture, session).await?, open_again);

    let ended = end_turn(
        &pool,
        session,
        TurnDisposition::EndedNonUser,
        evidence("second", 21),
        None,
        status_sink(),
    )
    .await?;
    assert!(ended.applied);
    let ended_row = attention_row(&fixture, session).await?;
    let lifecycle = &ended_row["payload"]["turn_lifecycle"];
    assert_eq!(lifecycle["turn_state"], "terminal");
    assert_eq!(lifecycle["generation"], next.generation);
    assert_eq!(
        lifecycle["provider_error"]["generation"],
        failure.generation
    );
    assert!(
        !block_provider_failure(&pool, session, next.generation, 1).await?,
        "a newer terminal turn cannot block on a failure carried from an older generation"
    );
    assert_eq!(attention_row(&fixture, session).await?, ended_row);
    Ok(())
}

#[tokio::test]
async fn provider_failure_counts_each_generation_once_and_uses_the_resume_budget() -> Result<()> {
    let fixture = Fixture::open().await?;
    let pool = fixture_pool(fixture.database.url())?;
    let session = seed_session(&fixture, "idle").await?;
    begin_turn(&pool, session, evidence("first", 10), status_sink()).await?;
    enter_wait(
        &pool,
        session,
        WaitKind::Input,
        "synthetic-question",
        evidence("first", 11),
        status_sink(),
    )
    .await?;

    let failed = record_provider_failure(
        &pool,
        session,
        RETRYABLE,
        evidence("first", 12),
        status_sink(),
    )
    .await?;
    assert!(
        failed.applied,
        "first failure applies to the current generation"
    );
    assert_eq!(failed.status.as_deref(), Some("idle"));
    let first = attention_row(&fixture, session).await?;
    let lifecycle = &first["payload"]["turn_lifecycle"];
    assert_eq!(lifecycle["generation"], 1);
    assert_eq!(lifecycle["turn_state"], "terminal");
    assert_eq!(lifecycle["outstanding_wait_tokens"], json!([]));
    assert_eq!(
        lifecycle["provider_error"],
        json!({
            "error_type": RETRYABLE.error_type, "message": RETRYABLE.message,
            "attempts": 1, "retryable": true, "generation": 1,
        })
    );
    assert!(first["state"].is_null());

    let duplicate = record_provider_failure(
        &pool,
        session,
        RETRYABLE,
        evidence("first", 13),
        status_sink(),
    )
    .await?;
    assert_eq!(duplicate.reason, Some(TransitionReason::Duplicate));
    assert!(!duplicate.applied);
    assert_eq!(attention_row(&fixture, session).await?, first);

    begin_turn(&pool, session, evidence("second", 20), status_sink()).await?;
    let exhausted = record_provider_failure(
        &pool,
        session,
        RETRYABLE,
        evidence("second", 21),
        status_sink(),
    )
    .await?;
    assert!(exhausted.applied);
    assert_eq!(exhausted.generation, 2);
    let blocked = attention_row(&fixture, session).await?;
    assert_eq!(blocked["state"], "blocked");
    assert_eq!(blocked["reason"], "provider_error");
    assert_eq!(blocked["kind"], "non_actionable");
    assert_eq!(blocked["fingerprint"], "provider_error:2:2");
    assert_eq!(blocked["payload"]["error_type"], RETRYABLE.error_type);
    assert_eq!(blocked["payload"]["message"], RETRYABLE.message);
    assert_eq!(
        blocked["payload"]["turn_lifecycle"]["provider_error"]["attempts"],
        2
    );
    assert_eq!(fixture.store.snapshot().await?.seq, 0);
    assert!(fixture.drain_events().is_empty());
    Ok(())
}

#[tokio::test]
async fn nonretryable_provider_failure_blocks_immediately_and_preserves_pause() -> Result<()> {
    let fixture = Fixture::open().await?;
    let pool = fixture_pool(fixture.database.url())?;
    let session = seed_session(&fixture, "idle").await?;
    begin_turn(&pool, session, evidence("current", 10), status_sink()).await?;
    fixture
        .client
        .execute(
            "UPDATE sessions SET status = 'paused' WHERE id = $1",
            &[&session],
        )
        .await?;

    let failed = record_provider_failure(
        &pool,
        session,
        NONRETRYABLE,
        evidence("current", 11),
        status_sink(),
    )
    .await?;
    assert!(
        failed.applied,
        "nonretryable failure still applies while paused"
    );
    assert_eq!(failed.status.as_deref(), Some("paused"));
    assert_eq!(stored_turn(&fixture, session).await?.0, "paused");
    let blocked = attention_row(&fixture, session).await?;
    assert_eq!(blocked["state"], "blocked");
    assert_eq!(blocked["fingerprint"], "provider_error:1:1");
    assert_eq!(
        blocked["payload"]["turn_lifecycle"]["provider_error"]["retryable"],
        false
    );
    assert_eq!(fixture.store.snapshot().await?.seq, 0);
    assert!(fixture.drain_events().is_empty());
    Ok(())
}

#[tokio::test]
async fn provider_failure_rejects_stale_generation_and_provider_key() -> Result<()> {
    let fixture = Fixture::open().await?;
    let pool = fixture_pool(fixture.database.url())?;
    let session = seed_session(&fixture, "idle").await?;
    begin_turn(&pool, session, evidence("current", 10), status_sink()).await?;
    let before = attention_row(&fixture, session).await?;
    let mut stale_generation = evidence("current", 11);
    stale_generation.generation = Some(0);
    for (observed, reason) in [
        (stale_generation, TransitionReason::StaleGeneration),
        (evidence("old", 11), TransitionReason::StaleProviderTurn),
    ] {
        let refused =
            record_provider_failure(&pool, session, NONRETRYABLE, observed, status_sink()).await?;
        assert_eq!(refused.reason, Some(reason));
        assert!(!refused.applied);
        assert_eq!(stored_turn(&fixture, session).await?.0, "active");
        assert_eq!(attention_row(&fixture, session).await?, before);
    }
    Ok(())
}

#[tokio::test]
async fn provider_failure_rolls_back_payload_and_attention_when_status_write_fails() -> Result<()> {
    let fixture = Fixture::open().await?;
    let pool = fixture_pool(fixture.database.url())?;
    let session = seed_session(&fixture, "idle").await?;
    begin_turn(&pool, session, evidence("current", 10), status_sink()).await?;
    let before = attention_row(&fixture, session).await?;
    fixture.client.batch_execute(
        "ALTER TABLE sessions ADD CONSTRAINT provider_failure_test_no_idle CHECK (status <> 'idle') NOT VALID",
    ).await?;

    let failure = record_provider_failure(
        &pool,
        session,
        NONRETRYABLE,
        evidence("current", 11),
        status_sink(),
    )
    .await;
    assert!(
        failure.is_err(),
        "the failed status write reaches the caller"
    );
    assert_eq!(stored_turn(&fixture, session).await?.0, "active");
    assert_eq!(attention_row(&fixture, session).await?, before);
    assert_eq!(fixture.store.snapshot().await?.seq, 0);
    assert!(fixture.drain_events().is_empty());
    Ok(())
}
