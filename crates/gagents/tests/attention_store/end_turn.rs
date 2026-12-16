use gobby_agents::turn::{ResumedTool, TurnDisposition, end_turn::end_turn, resumed_work};

use super::{
    Fixture, Result, TransitionReason, WaitKind, begin_turn, enter_wait, evidence, fixture_pool,
    json, prompt_evidence, queued_prompt, seed_session, status_sink, stored_turn, wall_time,
};

#[tokio::test]
async fn terminal_turn_clears_waits_and_uses_status_precedence() -> Result<()> {
    let fixture = Fixture::open().await?;
    let pool = fixture_pool(fixture.database.url())?;
    let owner = seed_session(&fixture, "active").await?;
    let provider_error = json!({
        "error_type": "synthetic_error", "message": "synthetic failure",
        "attempts": 1, "retryable": true, "generation": 1
    });
    for (disposition, paused, armed, expected_status, expected_disposition) in [
        (
            TurnDisposition::Completed,
            false,
            false,
            "idle",
            "completed",
        ),
        (
            TurnDisposition::Completed,
            false,
            true,
            "waiting",
            "completed",
        ),
        (
            TurnDisposition::EndedNonUser,
            false,
            true,
            "waiting",
            "ended_non_user",
        ),
        (
            TurnDisposition::UserInterrupted,
            false,
            true,
            "interrupted",
            "user_interrupted",
        ),
        (
            TurnDisposition::UserInterrupted,
            true,
            true,
            "paused",
            "user_interrupted",
        ),
    ] {
        let session = seed_session(&fixture, "idle").await?;
        begin_turn(&pool, session, evidence("turn", 10), status_sink()).await?;
        resumed_work(
            &pool,
            session,
            evidence("turn", 11),
            Some(ResumedTool::Start),
            status_sink(),
        )
        .await?;
        enter_wait(
            &pool,
            session,
            WaitKind::Input,
            "question",
            evidence("turn", 12),
            status_sink(),
        )
        .await?;
        fixture.client.execute(
            "UPDATE attention_states SET payload = jsonb_set(payload, '{turn_lifecycle,provider_error}', $2)
             WHERE entry_id = $1",
            &[&format!("session:{session}"), &provider_error],
        ).await?;
        if armed {
            let id = session.to_string();
            fixture.client.execute(
                "INSERT INTO coordination_waits
                    (id, waiter_session_id, owner_session_id, condition_key, reply, expires_at, outcome)
                 VALUES ($1, $2, $3, $1, true, clock_timestamp() + interval '1 day', 'waiting')",
                &[&id, &session, &owner],
            ).await?;
        }
        if paused {
            fixture
                .client
                .execute(
                    "UPDATE sessions SET status = 'paused' WHERE id = $1",
                    &[&session],
                )
                .await?;
        }
        let transition = end_turn(
            &pool,
            session,
            disposition,
            evidence("turn", 13),
            None,
            status_sink(),
        )
        .await?;
        assert!(
            transition.applied,
            "terminal evidence must apply for {disposition:?}"
        );
        assert_eq!(transition.generation, 1);
        assert_eq!(transition.status.as_deref(), Some(expected_status));
        let (status, payload) = stored_turn(&fixture, session).await?;
        let payload = payload.expect("terminal evidence persists a lifecycle");
        assert_eq!(status, expected_status);
        assert_eq!(payload["turn_lifecycle"]["turn_state"], "terminal");
        assert_eq!(
            payload["turn_lifecycle"]["disposition"],
            expected_disposition
        );
        assert_eq!(
            payload["turn_lifecycle"]["outstanding_wait_tokens"],
            json!([])
        );
        assert_eq!(payload["turn_lifecycle"]["open_tools"], json!([]));
        let expected_error = if disposition == TurnDisposition::Completed {
            json!(null)
        } else {
            provider_error.clone()
        };
        assert_eq!(payload["turn_lifecycle"]["provider_error"], expected_error);
    }
    assert_eq!(fixture.store.snapshot().await?.seq, 0);
    assert!(fixture.drain_events().is_empty());
    Ok(())
}

#[tokio::test]
async fn terminal_turn_ignores_unknown_and_rejects_stale_evidence() -> Result<()> {
    let fixture = Fixture::open().await?;
    let pool = fixture_pool(fixture.database.url())?;
    let session = seed_session(&fixture, "idle").await?;
    begin_turn(&pool, session, evidence("current", 10), status_sink()).await?;
    let before = stored_turn(&fixture, session).await?;
    let mut stale_generation = evidence("current", 11);
    stale_generation.generation = Some(0);
    for (disposition, observed, expected_reason) in [
        (
            TurnDisposition::Unknown,
            evidence("current", 11),
            TransitionReason::Duplicate,
        ),
        (
            TurnDisposition::Completed,
            stale_generation,
            TransitionReason::StaleGeneration,
        ),
        (
            TurnDisposition::Completed,
            evidence("old", 11),
            TransitionReason::StaleProviderTurn,
        ),
    ] {
        let transition =
            end_turn(&pool, session, disposition, observed, None, status_sink()).await?;
        assert_eq!(transition.reason, Some(expected_reason));
        assert!(!transition.applied);
        assert_eq!(stored_turn(&fixture, session).await?, before);
    }
    Ok(())
}

#[tokio::test]
async fn terminal_turn_fences_an_old_key_and_adopts_matching_queued_evidence() -> Result<()> {
    let fixture = Fixture::open().await?;
    let pool = fixture_pool(fixture.database.url())?;
    let session = seed_session(&fixture, "idle").await?;
    begin_turn(&pool, session, prompt_evidence("old", 10), status_sink()).await?;
    let before = stored_turn(&fixture, session).await?;
    let prompt = queued_prompt("new", 20);
    let delayed = end_turn(
        &pool,
        session,
        TurnDisposition::Completed,
        prompt_evidence("old", 30),
        Some(prompt.clone()),
        status_sink(),
    )
    .await?;
    assert_eq!(delayed.reason, Some(TransitionReason::StaleProviderTurn));
    assert!(!delayed.applied);
    assert_eq!(stored_turn(&fixture, session).await?, before);

    let terminal = end_turn(
        &pool,
        session,
        TurnDisposition::Completed,
        prompt_evidence("new", 30),
        Some(prompt),
        status_sink(),
    )
    .await?;
    assert!(terminal.queued_prompt_adopted);
    assert!(terminal.applied);
    assert_eq!(terminal.generation, 2);
    let (status, payload) = stored_turn(&fixture, session).await?;
    let payload = payload.expect("terminal evidence persists a lifecycle");
    assert_eq!(status, "idle");
    assert_eq!(payload["turn_lifecycle"]["turn_state"], "terminal");
    assert_eq!(payload["turn_lifecycle"]["provider_turn_key"], "new");
    assert_eq!(
        payload["turn_lifecycle"]["started_at"],
        wall_time(20).to_rfc3339()
    );
    Ok(())
}

#[tokio::test]
async fn terminal_turn_rolls_back_when_the_status_write_fails() -> Result<()> {
    let fixture = Fixture::open().await?;
    let pool = fixture_pool(fixture.database.url())?;
    let session = seed_session(&fixture, "idle").await?;
    begin_turn(&pool, session, evidence("turn", 10), status_sink()).await?;
    let before = stored_turn(&fixture, session).await?;
    fixture.client.batch_execute(
        "ALTER TABLE sessions ADD CONSTRAINT end_turn_test_no_idle CHECK (status <> 'idle') NOT VALID",
    ).await?;
    let result = end_turn(
        &pool,
        session,
        TurnDisposition::Completed,
        evidence("turn", 11),
        None,
        status_sink(),
    )
    .await;
    assert!(
        result.is_err(),
        "the failed status write must reach the caller"
    );
    assert_eq!(stored_turn(&fixture, session).await?, before);
    assert_eq!(fixture.store.snapshot().await?.seq, 0);
    assert!(fixture.drain_events().is_empty());
    Ok(())
}
