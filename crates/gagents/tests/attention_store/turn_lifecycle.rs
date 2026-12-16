use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use chrono::TimeDelta;
use gobby_agents::turn::{
    Cursor, TransitionReason, TurnEvidence, WaitKind, begin_turn, enter_wait,
};
use gobby_core::json::Json;
use gobby_sessions::mutate::StatusSink;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{Fixture, fixture_pool, wall_time};

async fn seed_session(fixture: &Fixture, status: &str) -> Result<Uuid> {
    let session = Uuid::new_v4();
    let owner = Uuid::new_v4();
    let machine = Uuid::new_v4();
    let project = Uuid::new_v4();
    let client = &fixture.client;
    client
        .execute(
            "INSERT INTO users (id, email, name, password_hash)
             VALUES ($1, 'turn@example.test', 'Fixture', 'fixture')",
            &[&owner],
        )
        .await?;
    client
        .execute(
            "INSERT INTO machines (id, hostname, owner_user_id) VALUES ($1, 'turn-test', $2)",
            &[&machine, &owner],
        )
        .await?;
    client
        .execute(
            "INSERT INTO projects (id, name) VALUES ($1, 'Fixture')",
            &[&project],
        )
        .await?;
    client
        .execute(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status)
             VALUES ($1, 'turn-test', $2, 'codex', $3, $4)",
            &[&session, &machine, &project, &status],
        )
        .await?;
    Ok(session)
}

async fn stored_turn(fixture: &Fixture, session: Uuid) -> Result<(String, Option<Value>)> {
    let row = fixture
        .client
        .query_one(
            "SELECT sessions.status, attention_states.payload
             FROM sessions LEFT JOIN attention_states ON attention_states.entry_id = $2
             WHERE sessions.id = $1",
            &[&session, &format!("session:{session}")],
        )
        .await?;
    Ok((row.try_get(0)?, row.try_get(1)?))
}

fn evidence(key: &str, seconds: u64) -> TurnEvidence {
    TurnEvidence {
        source: "codex".into(),
        generation: None,
        provider_turn_key: Some(key.into()),
        request_id: Some("synthetic-request".into()),
        cursor: Some(Cursor::try_from(&Json::Str("synthetic-cursor".into())).unwrap()),
        event_time: wall_time(seconds),
    }
}

fn status_sink() -> StatusSink {
    Arc::new(|_| {})
}

#[tokio::test]
async fn enter_wait_persists_overlapping_waits_without_replacing_the_generation() -> Result<()> {
    let fixture = Fixture::open().await?;
    let pool = fixture_pool(fixture.database.url())?;
    let session = seed_session(&fixture, "idle").await?;
    begin_turn(&pool, session, evidence("turn", 10), status_sink()).await?;

    for (kind, token, expected_status, wire_kind) in [
        (WaitKind::Handoff, "first", "awaiting_handoff", "handoff"),
        (
            WaitKind::Approval,
            "second",
            "awaiting_approval",
            "approval",
        ),
        (WaitKind::Input, "third", "awaiting_input", "input"),
        (WaitKind::Approval, "fourth", "awaiting_input", "approval"),
    ] {
        let result = enter_wait(
            &pool,
            session,
            kind,
            token,
            evidence("turn", 20),
            status_sink(),
        )
        .await?;
        assert!(result.applied, "a new token must protect the current turn");
        assert_eq!(result.generation, 1);
        assert_eq!(result.status.as_deref(), Some(expected_status));
        let (status, payload) = stored_turn(&fixture, session).await?;
        assert_eq!(status, expected_status);
        let payload = payload.expect("persisted turn lifecycle");
        let lifecycle = &payload["turn_lifecycle"];
        assert_eq!(lifecycle["prior_status"], "active");
        assert_eq!(lifecycle["started_at"], wall_time(10).to_rfc3339());
        assert_eq!(
            lifecycle["outstanding_wait_tokens"]
                .as_array()
                .unwrap()
                .last(),
            Some(&json!({
                "token": token, "kind": wire_kind, "state": "open",
                "request_id": "synthetic-request",
            }))
        );
    }

    let (_, payload) = stored_turn(&fixture, session).await?;
    let payload = payload.expect("persisted turn lifecycle");
    assert_eq!(
        payload["turn_lifecycle"]["outstanding_wait_tokens"]
            .as_array()
            .unwrap()
            .len(),
        4
    );
    assert_eq!(
        payload["turn_lifecycle"]["request_ids"],
        json!(["synthetic-request", "first", "second", "third", "fourth"])
    );
    assert_eq!(fixture.store.snapshot().await?.seq, 0);
    assert!(fixture.drain_events().is_empty());
    Ok(())
}

#[tokio::test]
async fn enter_wait_deduplicates_an_existing_token_and_a_seen_request_id() -> Result<()> {
    let fixture = Fixture::open().await?;
    let pool = fixture_pool(fixture.database.url())?;
    let session = seed_session(&fixture, "idle").await?;
    begin_turn(&pool, session, evidence("turn", 10), status_sink()).await?;
    let active = stored_turn(&fixture, session).await?;
    let seen = enter_wait(
        &pool,
        session,
        WaitKind::Input,
        "synthetic-request",
        evidence("turn", 20),
        status_sink(),
    )
    .await?;
    assert_eq!(seen.reason, Some(TransitionReason::Duplicate));
    assert!(!seen.applied);
    assert_eq!(stored_turn(&fixture, session).await?, active);

    enter_wait(
        &pool,
        session,
        WaitKind::Approval,
        "wait",
        evidence("turn", 21),
        status_sink(),
    )
    .await?;
    let awaiting = stored_turn(&fixture, session).await?;
    let repeat = enter_wait(
        &pool,
        session,
        WaitKind::Input,
        "wait",
        evidence("turn", 22),
        status_sink(),
    )
    .await?;
    assert_eq!(repeat.reason, Some(TransitionReason::Duplicate));
    assert!(!repeat.applied);
    assert_eq!(repeat.status.as_deref(), Some("awaiting_approval"));
    assert_eq!(stored_turn(&fixture, session).await?, awaiting);

    fixture
        .client
        .execute(
            "UPDATE sessions SET status = 'active' WHERE id = $1",
            &[&session],
        )
        .await?;
    let entry = format!("session:{session}");
    fixture
        .client
        .execute(
            "UPDATE attention_states SET updated_at = '2000-01-01' WHERE entry_id = $1",
            &[&entry],
        )
        .await?;
    let repaired = enter_wait(
        &pool,
        session,
        WaitKind::Input,
        "wait",
        evidence("turn", 23),
        status_sink(),
    )
    .await?;
    assert!(repaired.applied);
    assert_eq!(stored_turn(&fixture, session).await?, awaiting);
    let rewritten: bool = fixture
        .client
        .query_one(
            "SELECT updated_at > '2000-01-01' FROM attention_states WHERE entry_id = $1",
            &[&entry],
        )
        .await?
        .try_get(0)?;
    assert!(
        rewritten,
        "status repair must persist the stored wait in the same transaction"
    );
    Ok(())
}

#[tokio::test]
async fn enter_wait_rejects_stale_generation_and_provider_evidence() -> Result<()> {
    let fixture = Fixture::open().await?;
    let pool = fixture_pool(fixture.database.url())?;
    let session = seed_session(&fixture, "idle").await?;
    begin_turn(&pool, session, evidence("current", 10), status_sink()).await?;
    let before = stored_turn(&fixture, session).await?;
    let mut old_generation = evidence("current", 20);
    old_generation.generation = Some(0);
    for (event, reason) in [
        (old_generation, TransitionReason::StaleGeneration),
        (
            evidence("previous", 21),
            TransitionReason::StaleProviderTurn,
        ),
    ] {
        let result = enter_wait(
            &pool,
            session,
            WaitKind::Input,
            "wait",
            event,
            status_sink(),
        )
        .await?;
        assert_eq!(result.reason, Some(reason));
        assert!(!result.applied);
        assert_eq!(result.generation, 1);
        assert_eq!(result.status.as_deref(), Some("active"));
        assert_eq!(stored_turn(&fixture, session).await?, before);
    }
    Ok(())
}

#[tokio::test]
async fn enter_wait_refuses_terminal_and_missing_sessions_without_a_write() -> Result<()> {
    let fixture = Fixture::open().await?;
    let pool = fixture_pool(fixture.database.url())?;
    let terminal = seed_session(&fixture, "expired").await?;
    let missing = Uuid::new_v4();
    for (session, reason, expected_status) in [
        (terminal, TransitionReason::SessionTerminal, Some("expired")),
        (missing, TransitionReason::SessionNotFound, None),
    ] {
        let result = enter_wait(
            &pool,
            session,
            WaitKind::Input,
            "late",
            evidence("turn", 20),
            status_sink(),
        )
        .await?;
        assert_eq!(result.reason, Some(reason));
        assert!(!result.applied);
        assert_eq!(result.status.as_deref(), expected_status);
        let entry = format!("session:{session}");
        assert!(
            fixture
                .client
                .query_opt(
                    "SELECT 1 FROM attention_states WHERE entry_id = $1",
                    &[&entry],
                )
                .await?
                .is_none()
        );
    }
    assert_eq!(
        stored_turn(&fixture, terminal).await?,
        ("expired".into(), None)
    );
    Ok(())
}

#[tokio::test]
async fn enter_wait_rolls_back_the_wait_when_the_status_write_fails() -> Result<()> {
    let fixture = Fixture::open().await?;
    let pool = fixture_pool(fixture.database.url())?;
    let session = seed_session(&fixture, "idle").await?;
    begin_turn(&pool, session, evidence("turn", 10), status_sink()).await?;
    let before = stored_turn(&fixture, session).await?;
    fixture.client.batch_execute(
        "ALTER TABLE sessions ADD CONSTRAINT turn_test_no_input CHECK (status <> 'awaiting_input')",
    ).await?;
    let result = enter_wait(
        &pool,
        session,
        WaitKind::Input,
        "wait",
        evidence("turn", 20),
        status_sink(),
    )
    .await;
    assert!(
        result.is_err(),
        "the failed session update must reach the caller"
    );
    assert_eq!(stored_turn(&fixture, session).await?, before);
    assert_eq!(fixture.store.snapshot().await?.seq, 0);
    assert!(fixture.drain_events().is_empty());
    Ok(())
}

#[tokio::test]
async fn begin_turn_opens_a_generation_and_ignores_the_same_open_key() -> Result<()> {
    let fixture = Fixture::open().await?;
    let pool = fixture_pool(fixture.database.url())?;
    let session = seed_session(&fixture, "idle").await?;
    let started = begin_turn(&pool, session, evidence("first", 10), status_sink()).await?;
    assert!(started.applied);
    assert_eq!(started.session_id, session);
    assert_eq!(started.generation, 1);
    assert_eq!(started.reason, None);
    assert!(!started.queued_prompt_adopted);
    assert_eq!(started.status.as_deref(), Some("active"));
    let expected = json!({
        "generation": 1, "provider_turn_key": "first", "outstanding_wait_tokens": [],
        "turn_state": "open", "disposition": null, "prior_status": "idle",
        "request_ids": ["synthetic-request"], "evidence_source": "codex",
        "cursor": "synthetic-cursor", "provider_error": null,
        "started_at": wall_time(10).to_rfc3339(), "open_tools": []
    });
    let persisted = stored_turn(&fixture, session).await?;
    assert_eq!(
        persisted,
        ("active".into(), Some(json!({"turn_lifecycle": expected})))
    );

    let repeat = begin_turn(&pool, session, evidence("first", 20), status_sink()).await?;
    assert!(!repeat.applied);
    assert_eq!(repeat.reason, Some(TransitionReason::Duplicate));
    assert_eq!(repeat.generation, started.generation);
    assert_eq!(stored_turn(&fixture, session).await?, persisted);
    assert_eq!(fixture.store.snapshot().await?.seq, 0);
    assert!(fixture.drain_events().is_empty());
    Ok(())
}

#[tokio::test]
async fn begin_turn_replaces_an_open_turn_without_rewinding_its_start() -> Result<()> {
    let fixture = Fixture::open().await?;
    let pool = fixture_pool(fixture.database.url())?;
    let session = seed_session(&fixture, "paused").await?;
    let started_at = wall_time(20) + TimeDelta::nanoseconds(123_456_789);
    let previous = json!({
        "other": "preserve",
        "turn_lifecycle": {
            "generation": 7, "turn_state": "open", "provider_turn_key": "old",
            "started_at": started_at.to_rfc3339(),
            "outstanding_wait_tokens": [{"token": "old-wait", "kind": "tool", "state": "waiting"}]
        }
    });
    fixture
        .seed(&json!({"entry": format!("session:{session}"), "payload": previous}))
        .await?;
    let replacement = begin_turn(&pool, session, evidence("new", 10), status_sink()).await?;
    assert!(replacement.applied);
    assert_eq!(replacement.generation, 8);
    let (status, payload) = stored_turn(&fixture, session).await?;
    assert_eq!(status, "active");
    let payload = payload.expect("begin_turn must persist the lifecycle");
    assert_eq!(payload["other"], "preserve");
    let lifecycle = &payload["turn_lifecycle"];
    assert_eq!(lifecycle["generation"], 8);
    assert_eq!(lifecycle["prior_status"], "paused");
    assert_eq!(lifecycle["outstanding_wait_tokens"], json!([]));
    assert_eq!(lifecycle["started_at"], started_at.to_rfc3339());
    Ok(())
}

#[tokio::test]
async fn begin_turn_refuses_terminal_and_missing_sessions_without_a_write() -> Result<()> {
    let fixture = Fixture::open().await?;
    let pool = fixture_pool(fixture.database.url())?;
    let session = seed_session(&fixture, "expired").await?;
    let terminal = begin_turn(&pool, session, evidence("late", 10), status_sink()).await?;
    assert!(!terminal.applied);
    assert_eq!(terminal.reason, Some(TransitionReason::SessionTerminal));
    assert_eq!(terminal.status.as_deref(), Some("expired"));
    assert_eq!(
        stored_turn(&fixture, session).await?,
        ("expired".into(), None)
    );

    let missing = Uuid::new_v4();
    let result = begin_turn(&pool, missing, evidence("unknown", 10), status_sink()).await?;
    assert!(!result.applied);
    assert_eq!(result.reason, Some(TransitionReason::SessionNotFound));
    assert_eq!(result.status, None);
    let entry = format!("session:{missing}");
    assert!(
        fixture
            .client
            .query_opt(
                "SELECT 1 FROM attention_states WHERE entry_id = $1",
                &[&entry]
            )
            .await?
            .is_none()
    );
    Ok(())
}

#[tokio::test]
async fn begin_turn_rolls_back_attention_when_the_status_write_fails() -> Result<()> {
    let fixture = Fixture::open().await?;
    let pool = fixture_pool(fixture.database.url())?;
    let session = seed_session(&fixture, "idle").await?;
    fixture
        .client
        .batch_execute(
            "ALTER TABLE sessions ADD CONSTRAINT turn_test_no_active CHECK (status <> 'active')",
        )
        .await?;
    let result = begin_turn(&pool, session, evidence("rejected", 10), status_sink()).await;
    assert!(
        result.is_err(),
        "the failed session update must reach the caller"
    );
    assert_eq!(stored_turn(&fixture, session).await?, ("idle".into(), None));
    assert_eq!(fixture.store.snapshot().await?.seq, 0);
    assert!(fixture.drain_events().is_empty());
    Ok(())
}

#[tokio::test]
async fn begin_turn_waits_for_a_shared_attention_writer_and_uses_its_generation() -> Result<()> {
    let fixture = Fixture::open().await?;
    let pool = fixture_pool(fixture.database.url())?;
    let session = seed_session(&fixture, "idle").await?;
    let entry = format!("session:{session}");
    fixture
        .seed(&json!({"entry": entry, "payload": {"turn_lifecycle": {"generation": 3}}}))
        .await?;
    fixture.client.batch_execute("BEGIN").await?;
    fixture
        .client
        .execute(
            "UPDATE attention_states SET payload = $2 WHERE entry_id = $1",
            &[&entry, &json!({"turn_lifecycle": {"generation": 7}})],
        )
        .await?;
    let begin = begin_turn(&pool, session, evidence("after-writer", 10), status_sink());
    tokio::pin!(begin);
    let blocked_by_writer = async {
        loop {
            let blocked: bool = fixture
                .client
                .query_one(
                    "SELECT EXISTS (SELECT 1 FROM pg_locks
                   WHERE NOT granted AND pg_backend_pid() = ANY(pg_blocking_pids(pid)))",
                    &[],
                )
                .await?
                .try_get(0)?;
            if blocked {
                return Ok::<(), tokio_postgres::Error>(());
            }
        }
    };
    tokio::select! {
        result = &mut begin => panic!("begin_turn returned before waiting on the attention writer: {result:?}"),
        result = tokio::time::timeout(Duration::from_secs(5), blocked_by_writer) => result??,
    }
    fixture.client.batch_execute("COMMIT").await?;
    let result = begin.await?;
    assert!(result.applied);
    assert_eq!(result.generation, 8);
    assert_eq!(stored_turn(&fixture, session).await?.0, "active");
    Ok(())
}
