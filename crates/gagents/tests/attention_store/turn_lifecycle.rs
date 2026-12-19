use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use anyhow::Result;
use chrono::TimeDelta;
use gobby_agents::turn::{
    Cursor, DatabaseTurnReducer, QueuedPromptObservation, ResumedTool, TransitionReason,
    TurnDisposition, TurnError, TurnEvidence, TurnReducer, TurnSnapshot, WaitKind, WaitResolution,
    begin_turn, current_turn, enter_wait, resolve_wait, resumed_work,
    resumed_work_with_queued_prompt,
};
use gobby_core::json::Json;
use gobby_sessions::mutate::StatusSink;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{Fixture, fixture_pool, wall_time};

mod end_turn;
mod provider_failure;

#[tokio::test]
async fn current_turn_reads_only_the_exact_session_snapshot() -> Result<()> {
    let fixture = Fixture::open().await?;
    let pool = fixture_pool(fixture.database.url())?;
    let session = seed_session(&fixture, "idle").await?;
    let other = seed_session(&fixture, "idle").await?;
    begin_turn(&pool, other, evidence("other", 10), status_sink()).await?;
    assert_eq!(current_turn(&pool, session).await, Ok(None));
    assert_eq!(current_turn(&pool, Uuid::new_v4()).await, Ok(None));
    assert_eq!(stored_turn(&fixture, session).await?, ("idle".into(), None));

    begin_turn(&pool, session, evidence("turn", 10), status_sink()).await?;
    let entry_id = format!("session:{session}");
    for (payload, expected) in [
        (
            json!({"turn_lifecycle": {"generation": 8, "provider_turn_key": "stored"}, "other": 1}),
            Some(TurnSnapshot {
                generation: 8,
                provider_turn_key: Some("stored".into()),
            }),
        ),
        (
            json!({"turn_lifecycle": {"generation": true, "provider_turn_key": ""}}),
            Some(TurnSnapshot {
                generation: 1,
                provider_turn_key: None,
            }),
        ),
        (
            json!({"turn_lifecycle": {"generation": -3, "provider_turn_key": ["bad"]}}),
            Some(TurnSnapshot {
                generation: 0,
                provider_turn_key: None,
            }),
        ),
        (json!({"other": 1}), None),
        (json!({"turn_lifecycle": []}), None),
    ] {
        fixture
            .client
            .execute(
                "UPDATE attention_states SET payload = $2 WHERE entry_id = $1",
                &[&entry_id, &payload],
            )
            .await?;
        let before = stored_turn(&fixture, session).await?;
        assert_eq!(
            current_turn(&pool, session).await,
            Ok(expected),
            "{payload}"
        );
        assert_eq!(stored_turn(&fixture, session).await?, before);
    }
    let overflow = json!({"turn_lifecycle": {"generation": u64::MAX}});
    fixture
        .client
        .execute(
            "UPDATE attention_states SET payload = $2 WHERE entry_id = $1",
            &[&entry_id, &overflow],
        )
        .await?;
    assert!(matches!(
        current_turn(&pool, session).await,
        Err(TurnError::Storage(_))
    ));
    Ok(())
}

#[tokio::test]
async fn database_turn_reducer_drives_the_existing_turn_transactions() -> Result<()> {
    let fixture = Fixture::open().await?;
    let pool = fixture_pool(fixture.database.url())?;
    let session = seed_session(&fixture, "idle").await?;
    begin_turn(&pool, session, evidence("turn", 10), status_sink()).await?;
    let events = Arc::new(AtomicUsize::new(0));
    let sink_events = Arc::clone(&events);
    let reducer = DatabaseTurnReducer::new(
        pool,
        Arc::new(move |_| {
            sink_events.fetch_add(1, Ordering::Relaxed);
        }),
    );
    let reducer: &dyn TurnReducer = &reducer;
    assert_eq!(
        reducer.current(session).await,
        Ok(Some(TurnSnapshot {
            generation: 1,
            provider_turn_key: Some("turn".into()),
        }))
    );
    let entered = reducer
        .enter_wait(session, WaitKind::Input, "wait", evidence("turn", 11))
        .await
        .expect("enter input wait");
    assert!(entered.applied);
    assert_eq!(entered.status.as_deref(), Some("awaiting_input"));
    let resolved = reducer
        .resolve_wait(
            session,
            "wait",
            WaitResolution::Resumed,
            evidence("turn", 12),
        )
        .await
        .expect("resolve input wait");
    assert!(resolved.applied);
    assert_eq!(resolved.status.as_deref(), Some("active"));
    let ended = reducer
        .end_turn(
            session,
            TurnDisposition::UserInterrupted,
            evidence("turn", 13),
        )
        .await
        .expect("end interrupted turn");
    assert!(ended.applied);
    let (status, payload) = stored_turn(&fixture, session).await?;
    assert_eq!(status, "interrupted");
    assert_eq!(
        payload.expect("persisted turn")["turn_lifecycle"]["disposition"],
        "user_interrupted"
    );
    assert_eq!(events.load(Ordering::Relaxed), 3);
    assert!(fixture.drain_events().is_empty());
    Ok(())
}

#[tokio::test]
async fn database_turn_reducer_distinguishes_invalid_tokens_from_stale_turns() -> Result<()> {
    let fixture = Fixture::open().await?;
    let pool = fixture_pool(fixture.database.url())?;
    let session = seed_session(&fixture, "idle").await?;
    begin_turn(&pool, session, evidence("turn", 10), status_sink()).await?;
    let reducer = DatabaseTurnReducer::new(pool, status_sink());
    let before = stored_turn(&fixture, session).await?;
    assert!(matches!(
        reducer
            .enter_wait(session, WaitKind::Input, "", evidence("turn", 11))
            .await,
        Err(TurnError::InvalidToken)
    ));
    assert!(matches!(
        reducer
            .resolve_wait(session, "", WaitResolution::Resumed, evidence("turn", 11))
            .await,
        Err(TurnError::InvalidToken)
    ));
    let mut stale = evidence("turn", 11);
    stale.generation = Some(0);
    let refused = reducer
        .end_turn(session, TurnDisposition::UserInterrupted, stale)
        .await
        .expect("stale observation returns a transition");
    assert!(!refused.applied);
    assert_eq!(refused.reason, Some(TransitionReason::StaleGeneration));
    assert_eq!(stored_turn(&fixture, session).await?, before);
    Ok(())
}

async fn seed_session(fixture: &Fixture, status: &str) -> Result<Uuid> {
    let session = Uuid::new_v4();
    let owner = Uuid::new_v4();
    let machine = Uuid::new_v4();
    let project = Uuid::new_v4();
    let email = format!("turn-{owner}@example.test");
    let project_name = format!("turn-{project}");
    let client = &fixture.client;
    client
        .execute(
            "INSERT INTO users (id, email, name, password_hash)
             VALUES ($1, $2, 'Fixture', 'fixture')",
            &[&owner, &email],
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
            "INSERT INTO projects (id, name) VALUES ($1, $2)",
            &[&project, &project_name],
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

fn queued_prompt(key: &str, seconds: u64) -> QueuedPromptObservation {
    QueuedPromptObservation {
        provider_turn_key: key.into(),
        submitted_at: wall_time(seconds),
    }
}

fn prompt_evidence(key: &str, seconds: u64) -> TurnEvidence {
    TurnEvidence {
        source: "claude".into(),
        request_id: Some("new-request".into()),
        ..evidence(key, seconds)
    }
}

#[tokio::test]
async fn resumed_work_adopts_a_newer_matching_queued_prompt_once() -> Result<()> {
    let fixture = Fixture::open().await?;
    let pool = fixture_pool(fixture.database.url())?;
    let session = seed_session(&fixture, "idle").await?;
    begin_turn(&pool, session, evidence("previous", 10), status_sink()).await?;
    enter_wait(
        &pool,
        session,
        WaitKind::Input,
        "old-input",
        evidence("previous", 11),
        status_sink(),
    )
    .await?;

    let adopted = resumed_work_with_queued_prompt(
        &pool,
        session,
        prompt_evidence("queued", 20),
        None,
        queued_prompt("queued", 15),
        status_sink(),
    )
    .await?;
    assert!(
        adopted.queued_prompt_adopted,
        "matching newer prompt must be adopted"
    );
    assert!(adopted.applied);
    assert_eq!(adopted.generation, 2);
    assert_eq!(adopted.status.as_deref(), Some("active"));
    let persisted = stored_turn(&fixture, session).await?;
    assert_eq!(persisted.0, "active");
    let payload = persisted.1.as_ref().expect("persisted turn lifecycle");
    let lifecycle = &payload["turn_lifecycle"];
    assert_eq!(lifecycle["generation"], 2);
    assert_eq!(lifecycle["provider_turn_key"], "queued");
    assert_eq!(lifecycle["started_at"], wall_time(15).to_rfc3339());
    assert_eq!(lifecycle["prior_status"], "awaiting_input");
    assert_eq!(lifecycle["outstanding_wait_tokens"], json!([]));
    assert_eq!(lifecycle["request_ids"], json!(["new-request"]));

    let repeated = resumed_work_with_queued_prompt(
        &pool,
        session,
        prompt_evidence("queued", 20),
        None,
        queued_prompt("queued", 15),
        status_sink(),
    )
    .await?;
    assert!(!repeated.queued_prompt_adopted);
    assert!(!repeated.applied);
    assert_eq!(repeated.reason, Some(TransitionReason::Duplicate));
    assert_eq!(stored_turn(&fixture, session).await?, persisted);
    assert_eq!(fixture.store.snapshot().await?.seq, 0);
    assert!(fixture.drain_events().is_empty());
    Ok(())
}

#[tokio::test]
async fn resumed_work_refuses_conflicting_queued_prompt_evidence_even_when_the_wait_is_resolving()
-> Result<()> {
    let fixture = Fixture::open().await?;
    let pool = fixture_pool(fixture.database.url())?;
    let session = seed_session(&fixture, "idle").await?;
    begin_turn(&pool, session, evidence("previous", 10), status_sink()).await?;
    enter_wait(
        &pool,
        session,
        WaitKind::Input,
        "wait",
        evidence("previous", 11),
        status_sink(),
    )
    .await?;
    resolve_wait(
        &pool,
        session,
        "wait",
        WaitResolution::Ambiguous,
        evidence("previous", 12),
        status_sink(),
    )
    .await?;
    let before = stored_turn(&fixture, session).await?;
    let mut already_attributed = prompt_evidence("queued", 20);
    already_attributed.generation = Some(1);
    for (event, observation) in [
        (
            prompt_evidence("different", 20),
            queued_prompt("queued", 15),
        ),
        (already_attributed, queued_prompt("queued", 15)),
        (prompt_evidence("queued", 20), queued_prompt("queued", 21)),
    ] {
        let result = resumed_work_with_queued_prompt(
            &pool,
            session,
            event,
            None,
            observation,
            status_sink(),
        )
        .await?;
        assert_eq!(result.reason, Some(TransitionReason::StaleProviderTurn));
        assert!(!result.applied);
        assert!(!result.queued_prompt_adopted);
        assert_eq!(result.generation, 1);
        assert_eq!(stored_turn(&fixture, session).await?, before);
    }
    Ok(())
}

#[tokio::test]
async fn resumed_work_keeps_current_work_when_the_observed_prompt_is_ineligible() -> Result<()> {
    let fixture = Fixture::open().await?;
    let pool = fixture_pool(fixture.database.url())?;
    let session = seed_session(&fixture, "idle").await?;
    begin_turn(&pool, session, evidence("current", 10), status_sink()).await?;
    let mut different_provider = prompt_evidence("unrelated", 20);
    different_provider.source = "codex".into();
    for (token, event, observation) in [
        (
            "old-observation",
            prompt_evidence("other", 20),
            queued_prompt("other", 9),
        ),
        (
            "known-key",
            prompt_evidence("current", 20),
            queued_prompt("later", 18),
        ),
        (
            "provider",
            different_provider,
            queued_prompt("unrelated", 18),
        ),
    ] {
        enter_wait(
            &pool,
            session,
            WaitKind::Input,
            token,
            evidence("current", 11),
            status_sink(),
        )
        .await?;
        resolve_wait(
            &pool,
            session,
            token,
            WaitResolution::Ambiguous,
            evidence("current", 12),
            status_sink(),
        )
        .await?;
        let result = resumed_work_with_queued_prompt(
            &pool,
            session,
            event,
            None,
            observation,
            status_sink(),
        )
        .await?;
        assert!(!result.queued_prompt_adopted);
        assert!(result.applied);
        assert_eq!(result.status.as_deref(), Some("active"));
        assert_eq!(result.generation, 1);
        let (_, payload) = stored_turn(&fixture, session).await?;
        let payload = payload.expect("persisted turn lifecycle");
        assert_eq!(payload["turn_lifecycle"]["provider_turn_key"], "current");
        assert_eq!(
            payload["turn_lifecycle"]["started_at"],
            wall_time(10).to_rfc3339()
        );
    }
    Ok(())
}

#[tokio::test]
async fn resolve_wait_protects_ambiguous_tokens_and_recomputes_the_remaining_wait() -> Result<()> {
    let fixture = Fixture::open().await?;
    let pool = fixture_pool(fixture.database.url())?;
    let session = seed_session(&fixture, "idle").await?;
    begin_turn(&pool, session, evidence("turn", 10), status_sink()).await?;
    for (kind, token) in [(WaitKind::Approval, "approve"), (WaitKind::Input, "input")] {
        enter_wait(
            &pool,
            session,
            kind,
            token,
            evidence("turn", 11),
            status_sink(),
        )
        .await?;
    }

    let ambiguous = resolve_wait(
        &pool,
        session,
        "input",
        WaitResolution::Ambiguous,
        evidence("turn", 20),
        status_sink(),
    )
    .await?;
    assert!(
        ambiguous.applied,
        "ambiguous result must mark the exact wait as resolving"
    );
    assert_eq!(ambiguous.generation, 1);
    assert_eq!(ambiguous.status.as_deref(), Some("awaiting_input"));
    let (status, payload) = stored_turn(&fixture, session).await?;
    assert_eq!(status, "awaiting_input");
    let payload = payload.expect("persisted turn lifecycle");
    assert_eq!(
        payload["turn_lifecycle"]["outstanding_wait_tokens"],
        json!([
            {"token": "approve", "kind": "approval", "state": "open", "request_id": "synthetic-request"},
            {"token": "input", "kind": "input", "state": "resolving", "request_id": "synthetic-request"}
        ])
    );
    let duplicate = resolve_wait(
        &pool,
        session,
        "input",
        WaitResolution::Ambiguous,
        evidence("turn", 20),
        status_sink(),
    )
    .await?;
    assert!(!duplicate.applied);
    assert_eq!(duplicate.reason, Some(TransitionReason::Duplicate));
    assert_eq!(
        stored_turn(&fixture, session).await?,
        (status, Some(payload))
    );

    for (token, state, len) in [("input", "awaiting_approval", 1), ("approve", "active", 0)] {
        let resumed = resolve_wait(
            &pool,
            session,
            token,
            WaitResolution::Resumed,
            evidence("turn", 21),
            status_sink(),
        )
        .await?;
        assert!(resumed.applied);
        let (status, payload) = stored_turn(&fixture, session).await?;
        assert_eq!(status, state);
        let payload = payload.expect("persisted turn lifecycle");
        assert_eq!(
            payload["turn_lifecycle"]["outstanding_wait_tokens"]
                .as_array()
                .unwrap()
                .len(),
            len
        );
    }
    assert_eq!(fixture.store.snapshot().await?.seq, 0);
    assert!(fixture.drain_events().is_empty());
    Ok(())
}

/// The token is the JSON-RPC id text the Codex app-server annotation gives both events.
#[tokio::test]
async fn codex_approval_under_its_json_rpc_id_goes_from_open_to_resolving() -> Result<()> {
    let fixture = Fixture::open().await?;
    let pool = fixture_pool(fixture.database.url())?;
    let session = seed_session(&fixture, "idle").await?;
    begin_turn(&pool, session, evidence("turn", 10), status_sink()).await?;

    let entered = enter_wait(
        &pool,
        session,
        WaitKind::Approval,
        "7",
        TurnEvidence {
            request_id: Some("item".into()),
            ..evidence("turn", 11)
        },
        status_sink(),
    )
    .await?;
    assert!(entered.applied);
    let (status, payload) = stored_turn(&fixture, session).await?;
    assert_eq!(status, "awaiting_approval");
    assert_eq!(
        payload.expect("persisted turn lifecycle")["turn_lifecycle"]["outstanding_wait_tokens"],
        json!([{"token": "7", "kind": "approval", "state": "open", "request_id": "item"}])
    );

    // The notification carries no turn key.
    let resolved = resolve_wait(
        &pool,
        session,
        "7",
        WaitResolution::Ambiguous,
        TurnEvidence {
            provider_turn_key: None,
            request_id: Some("7".into()),
            ..evidence("turn", 12)
        },
        status_sink(),
    )
    .await?;
    assert!(resolved.applied);
    let (status, payload) = stored_turn(&fixture, session).await?;
    assert_eq!(status, "awaiting_approval");
    assert_eq!(
        payload.expect("persisted turn lifecycle")["turn_lifecycle"]["outstanding_wait_tokens"],
        json!([{"token": "7", "kind": "approval", "state": "resolving", "request_id": "item"}])
    );
    Ok(())
}

#[tokio::test]
async fn resolve_wait_ignores_unknown_tokens_and_stale_evidence_and_abandons_exact_waits()
-> Result<()> {
    let fixture = Fixture::open().await?;
    let pool = fixture_pool(fixture.database.url())?;
    let session = seed_session(&fixture, "idle").await?;
    begin_turn(&pool, session, evidence("turn", 10), status_sink()).await?;
    enter_wait(
        &pool,
        session,
        WaitKind::Handoff,
        "handoff-token",
        evidence("turn", 11),
        status_sink(),
    )
    .await?;
    let before = stored_turn(&fixture, session).await?;
    let mut stale_generation = evidence("turn", 20);
    stale_generation.generation = Some(0);
    for (token, event, reason) in [
        ("missing", evidence("turn", 20), TransitionReason::Duplicate),
        (
            "handoff-token",
            stale_generation,
            TransitionReason::StaleGeneration,
        ),
        (
            "handoff-token",
            evidence("old", 20),
            TransitionReason::StaleProviderTurn,
        ),
    ] {
        let result = resolve_wait(
            &pool,
            session,
            token,
            WaitResolution::Abandoned,
            event,
            status_sink(),
        )
        .await?;
        assert_eq!(result.reason, Some(reason));
        assert!(!result.applied);
        assert_eq!(stored_turn(&fixture, session).await?, before);
    }

    let abandoned = resolve_wait(
        &pool,
        session,
        "handoff-token",
        WaitResolution::Abandoned,
        evidence("turn", 21),
        status_sink(),
    )
    .await?;
    assert!(abandoned.applied);
    assert_eq!(abandoned.status.as_deref(), Some("idle"));
    let (status, payload) = stored_turn(&fixture, session).await?;
    assert_eq!(status, "idle");
    assert_eq!(
        payload.unwrap()["turn_lifecycle"]["outstanding_wait_tokens"],
        json!([])
    );
    Ok(())
}

#[tokio::test]
async fn resumed_work_requires_current_evidence_or_all_waits_resolving() -> Result<()> {
    let fixture = Fixture::open().await?;
    let pool = fixture_pool(fixture.database.url())?;
    let session = seed_session(&fixture, "idle").await?;
    begin_turn(&pool, session, evidence("stored", 10), status_sink()).await?;
    for (kind, token) in [(WaitKind::Approval, "approve"), (WaitKind::Input, "input")] {
        enter_wait(
            &pool,
            session,
            kind,
            token,
            evidence("stored", 11),
            status_sink(),
        )
        .await?;
    }
    let before = stored_turn(&fixture, session).await?;
    let refused =
        resumed_work(&pool, session, evidence("new-key", 20), None, status_sink()).await?;
    assert_eq!(refused.reason, Some(TransitionReason::StaleProviderTurn));
    assert!(!refused.applied);
    assert_eq!(stored_turn(&fixture, session).await?, before);

    resolve_wait(
        &pool,
        session,
        "approve",
        WaitResolution::Ambiguous,
        evidence("stored", 21),
        status_sink(),
    )
    .await?;
    let partially_resolving = stored_turn(&fixture, session).await?;
    let refused =
        resumed_work(&pool, session, evidence("new-key", 22), None, status_sink()).await?;
    assert_eq!(refused.reason, Some(TransitionReason::StaleProviderTurn));
    assert_eq!(stored_turn(&fixture, session).await?, partially_resolving);

    resolve_wait(
        &pool,
        session,
        "input",
        WaitResolution::Ambiguous,
        evidence("stored", 23),
        status_sink(),
    )
    .await?;
    let all_resolving = stored_turn(&fixture, session).await?;
    let mut stale_generation = evidence("new-key", 24);
    stale_generation.generation = Some(0);
    let refused = resumed_work(&pool, session, stale_generation, None, status_sink()).await?;
    assert_eq!(refused.reason, Some(TransitionReason::StaleGeneration));
    assert_eq!(stored_turn(&fixture, session).await?, all_resolving);

    let confirmed =
        resumed_work(&pool, session, evidence("new-key", 25), None, status_sink()).await?;
    assert!(confirmed.applied);
    assert_eq!(confirmed.generation, 1);
    assert!(!confirmed.queued_prompt_adopted);
    let (status, payload) = stored_turn(&fixture, session).await?;
    assert_eq!(status, "active");
    let payload = payload.expect("persisted turn lifecycle");
    let lifecycle = &payload["turn_lifecycle"];
    assert_eq!(lifecycle["outstanding_wait_tokens"], json!([]));
    assert_eq!(lifecycle["provider_turn_key"], "stored");
    assert_eq!(lifecycle["started_at"], wall_time(10).to_rfc3339());
    Ok(())
}

#[tokio::test]
async fn resumed_work_pairs_tools_by_request_and_counts_unkeyed_calls() -> Result<()> {
    let fixture = Fixture::open().await?;
    let pool = fixture_pool(fixture.database.url())?;
    let session = seed_session(&fixture, "idle").await?;
    begin_turn(&pool, session, evidence("turn", 10), status_sink()).await?;
    enter_wait(
        &pool,
        session,
        WaitKind::Input,
        "ask",
        evidence("turn", 11),
        status_sink(),
    )
    .await?;
    let t20 = wall_time(20).to_rfc3339();
    let t21 = wall_time(21).to_rfc3339();
    let t22 = wall_time(22).to_rfc3339();
    let t23 = wall_time(23).to_rfc3339();
    for (seconds, request, tool, expected) in [
        (20, Some("tool"), ResumedTool::Start, json!([["tool", t20]])),
        (21, Some("tool"), ResumedTool::Start, json!([["tool", t21]])),
        (
            22,
            None,
            ResumedTool::Start,
            json!([["tool", t21], ["", t22]]),
        ),
        (
            23,
            None,
            ResumedTool::Start,
            json!([["tool", t21], ["", t22], ["", t23]]),
        ),
        (
            24,
            Some("tool"),
            ResumedTool::Finish,
            json!([["", t22], ["", t23]]),
        ),
        (25, None, ResumedTool::Finish, json!([["", t23]])),
        (26, None, ResumedTool::Finish, json!([])),
    ] {
        let mut event = evidence("turn", seconds);
        event.request_id = request.map(str::to_owned);
        let result = resumed_work(&pool, session, event, Some(tool), status_sink()).await?;
        assert!(
            result.applied,
            "the tool observation must update current work"
        );
        assert_eq!(result.generation, 1);
        let (status, payload) = stored_turn(&fixture, session).await?;
        assert_eq!(status, "active");
        let payload = payload.expect("persisted turn lifecycle");
        let lifecycle = &payload["turn_lifecycle"];
        assert_eq!(lifecycle["open_tools"], expected);
        assert_eq!(lifecycle["outstanding_wait_tokens"], json!([]));
    }
    assert_eq!(fixture.store.snapshot().await?.seq, 0);
    assert!(fixture.drain_events().is_empty());
    Ok(())
}

#[tokio::test]
async fn resolve_and_resume_roll_back_the_waits_when_status_write_fails() -> Result<()> {
    let fixture = Fixture::open().await?;
    let pool = fixture_pool(fixture.database.url())?;
    let session = seed_session(&fixture, "idle").await?;
    begin_turn(&pool, session, evidence("turn", 10), status_sink()).await?;
    enter_wait(
        &pool,
        session,
        WaitKind::Input,
        "ask",
        evidence("turn", 11),
        status_sink(),
    )
    .await?;
    let before = stored_turn(&fixture, session).await?;
    fixture
        .client
        .batch_execute(
            "ALTER TABLE sessions ADD CONSTRAINT turn_test_no_resume CHECK (status <> 'active')",
        )
        .await?;
    let resolved = resolve_wait(
        &pool,
        session,
        "ask",
        WaitResolution::Resumed,
        evidence("turn", 20),
        status_sink(),
    )
    .await;
    assert!(
        resolved.is_err(),
        "the failed resolve status write must reach the caller"
    );
    assert_eq!(stored_turn(&fixture, session).await?, before);
    let resumed = resumed_work(&pool, session, evidence("turn", 21), None, status_sink()).await;
    assert!(
        resumed.is_err(),
        "the failed resume status write must reach the caller"
    );
    assert_eq!(stored_turn(&fixture, session).await?, before);
    assert_eq!(fixture.store.snapshot().await?.seq, 0);
    assert!(fixture.drain_events().is_empty());
    Ok(())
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
