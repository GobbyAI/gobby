//! Hub rows for the turn waits the store writes: each create enters its session's turn wait,
//! and each settle resolves it from the row (Python pending_interactions.py create, resolve,
//! expire, expire_all_pending and `_resolve_lifecycle_wait`), under one store-wide turn gate.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anyhow::Result;
use chrono::Utc;
use gobby_agents::turn::{TurnEvidence, TurnReducer, WaitKind, WaitResolution};
use serde_json::{Value, json};
use uuid::Uuid;

use super::db_tests::{Captured, Fixture, spawn_waiter};
use super::tests::{Op, TurnCall};
use super::{Held, NewInteraction, PendingInteractionStore};

const SOURCE: &str = "pending_interaction:claude";
const BOUND: Duration = Duration::from_secs(10);

type RowState = (String, Option<String>, Option<Value>, bool);

fn entered(session: Uuid, kind: WaitKind, id: Uuid) -> TurnCall {
    TurnCall::Enter {
        session,
        kind,
        token: id.to_string(),
        source: SOURCE.to_owned(),
        request_id: Some(id.to_string()),
    }
}

fn resolved(session: Uuid, id: Uuid, resolution: WaitResolution) -> TurnCall {
    TurnCall::Resolve {
        session,
        token: id.to_string(),
        resolution,
        source: SOURCE.to_owned(),
        request_id: Some(id.to_string()),
    }
}

/// The resolutions recorded for one interaction's token, in order.
fn resolves_of(calls: &[TurnCall], id: Uuid) -> Vec<TurnCall> {
    let token = id.to_string();
    calls
        .iter()
        .filter(|call| matches!(call, TurnCall::Resolve { .. }) && call.token() == token)
        .cloned()
        .collect()
}

/// Every resolved token was entered earlier in `calls`.
fn assert_entered_before_resolved(calls: &[TurnCall]) {
    for (at, call) in calls.iter().enumerate() {
        if matches!(call, TurnCall::Resolve { .. }) {
            assert!(
                calls[..at]
                    .iter()
                    .any(|earlier| matches!(earlier, TurnCall::Enter { .. })
                        && earlier.token() == call.token()),
                "token {} resolved before it was entered",
                call.token()
            );
        }
    }
}

/// Polls `done` every 20 ms until it holds, failing the row after ten seconds.
async fn until(what: &str, mut done: impl FnMut() -> bool) -> Result<()> {
    let deadline = tokio::time::Instant::now() + BOUND;
    while !done() {
        anyhow::ensure!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {what}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    Ok(())
}

/// A create from provider `claude` that owns its store handle, for a spawned task.
async fn create_on(
    store: Arc<PendingInteractionStore>,
    session_id: Uuid,
    kind: &'static str,
    timeout_seconds: u32,
) -> Result<Held> {
    let payload = json!({"tool_name": "Bash", "arguments": {"command": "ls"}});
    store
        .create(NewInteraction {
            session_id,
            kind,
            provider: "claude",
            tool_name: (kind == "tool").then_some("Bash"),
            payload: &payload,
            timeout_seconds,
        })
        .await
}

fn pending() -> RowState {
    ("pending".into(), None, None, false)
}

fn expired() -> RowState {
    ("expired".into(), Some("timeout".into()), None, true)
}

/// Items 4 and 10: a create enters its session's turn wait, keyed by the interaction id, before
/// it returns: `tool` waits for approval and `ask_user` for input.
#[tokio::test]
async fn serial_db_create_enters_the_turn_wait_before_returning() -> Result<()> {
    let db = Fixture::new().await?;
    let session = Uuid::new_v4();
    let tool = db.create(session, "tool", 300).await?;
    assert_eq!(
        db.turns.calls(),
        vec![entered(session, WaitKind::Approval, tool)]
    );
    let ask = db.create(session, "ask_user", 300).await?;
    assert_eq!(
        db.turns.calls(),
        vec![
            entered(session, WaitKind::Approval, tool),
            entered(session, WaitKind::Input, ask),
        ]
    );
    Ok(())
}

/// A resolve settles the turn wait with the row's session, by Python's table: a plain deny
/// resumes, a refused plan abandons, an unknown decision is ambiguous.
#[tokio::test]
async fn serial_db_resolve_settles_the_turn_wait_from_the_row() -> Result<()> {
    use WaitResolution::{Abandoned, Ambiguous, Resumed};
    let db = Fixture::new().await?;
    for (kind, decision, expected) in [
        ("tool", "approve", Resumed),
        ("tool", "deny", Resumed),
        ("plan", "deny", Abandoned),
        ("tool", "shrug", Ambiguous),
    ] {
        let session = Uuid::new_v4();
        let id = db.create(session, kind, 300).await?;
        let waiter = spawn_waiter(&db.store, id).await;
        assert!(db.store.resolve(id, decision, None).await?);
        assert_eq!(
            waiter.await?,
            json!({"decision": decision, "response": null})
        );
        assert_eq!(
            resolves_of(&db.turns.calls(), id),
            vec![resolved(session, id, expected)],
            "kind {kind}, decision {decision}"
        );
    }
    Ok(())
}

/// An expire, and a timeout, each abandon the turn wait once; a second expire writes nothing.
#[tokio::test]
async fn serial_db_expire_and_timeout_abandon_the_turn_wait() -> Result<()> {
    let db = Fixture::new().await?;
    let session = Uuid::new_v4();
    let id = db.create(session, "tool", 300).await?;
    db.store.expire(id).await?;
    db.store.expire(id).await?;
    assert_eq!(
        resolves_of(&db.turns.calls(), id),
        vec![resolved(session, id, WaitResolution::Abandoned)]
    );

    let timed = Uuid::new_v4();
    let late = db.create(timed, "tool", 1).await?;
    let answer = tokio::time::timeout(BOUND, db.store.wait(late)).await?;
    assert_eq!(answer, json!({"decision": "timeout"}));
    assert_eq!(
        resolves_of(&db.turns.calls(), late),
        vec![resolved(timed, late, WaitResolution::Abandoned)]
    );
    Ok(())
}

/// A supersede abandons the old token's wait before it enters the new one.
#[tokio::test]
async fn serial_db_supersede_abandons_then_enters() -> Result<()> {
    let db = Fixture::new().await?;
    let session = Uuid::new_v4();
    let first = db.create(session, "tool", 300).await?;
    let second = db.create(session, "tool", 300).await?;
    assert_eq!(
        db.turns.calls(),
        vec![
            entered(session, WaitKind::Approval, first),
            resolved(session, first, WaitResolution::Abandoned),
            entered(session, WaitKind::Approval, second),
        ]
    );
    Ok(())
}

/// Item 11: every settle writes its turn wait whatever became of the delivery: a wait task
/// aborted before the resolve, and an interaction never waited on, at its timeout and at its
/// supersede.
#[tokio::test]
async fn serial_db_settles_with_the_delivery_gone() -> Result<()> {
    let db = Fixture::new().await?;

    let aborted = Uuid::new_v4();
    let held = db.create_held(aborted, "tool", 300).await?;
    let answered = held.id();
    let waiter = tokio::spawn(held.wait());
    tokio::task::yield_now().await;
    waiter.abort();
    assert!(waiter.await.is_err_and(|error| error.is_cancelled()));
    assert!(db.store.resolve(answered, "approve", None).await?);
    assert_eq!(
        resolves_of(&db.turns.calls(), answered),
        vec![resolved(aborted, answered, WaitResolution::Resumed)]
    );

    let unwaited = Uuid::new_v4();
    let timed = db.create(unwaited, "tool", 1).await?;
    until("the unwaited timeout's turn write", || {
        !resolves_of(&db.turns.calls(), timed).is_empty()
    })
    .await?;
    assert_eq!(
        resolves_of(&db.turns.calls(), timed),
        vec![resolved(unwaited, timed, WaitResolution::Abandoned)]
    );

    let replaced = Uuid::new_v4();
    let old = db.create(replaced, "ask_user", 300).await?;
    db.create(replaced, "ask_user", 300).await?;
    assert_eq!(
        resolves_of(&db.turns.calls(), old),
        vec![resolved(replaced, old, WaitResolution::Abandoned)]
    );
    Ok(())
}

/// Item 6: a resolve that finds no pending row answers false and writes no turn wait, neither
/// the later interaction's nor a wait entered by another writer with its own token.
#[tokio::test]
async fn serial_db_late_resolve_changes_no_turn_wait() -> Result<()> {
    let db = Fixture::new().await?;
    let session = Uuid::new_v4();
    let first = db.create(session, "tool", 300).await?;
    db.store.expire(first).await?;
    let second = db.create(session, "tool", 300).await?;
    db.turns
        .enter_wait(
            session,
            WaitKind::Input,
            "composer-wait",
            TurnEvidence {
                source: "composer".to_owned(),
                generation: None,
                provider_turn_key: None,
                request_id: None,
                cursor: None,
                event_time: Utc::now(),
            },
        )
        .await
        .map_err(|error| anyhow::anyhow!("stand-in enter refused: {error:?}"))?;
    let before = db.turns.calls();
    assert!(!db.store.resolve(first, "approve", None).await?);
    assert_eq!(db.turns.calls(), before);
    assert_eq!(db.row(second).await?, pending());
    Ok(())
}

/// Item 12: shutdown and an unknown interaction deny without resolving any turn wait.
#[tokio::test]
async fn serial_db_shutdown_and_unknown_never_resolve() -> Result<()> {
    let db = Fixture::new().await?;
    let id = db.create(Uuid::new_v4(), "tool", 300).await?;
    let waiter = spawn_waiter(&db.store, id).await;
    db.store.cleanup();
    assert_eq!(
        waiter.await?,
        json!({"decision": "deny", "reason": "daemon_shutdown"})
    );
    assert_eq!(
        db.store.wait(Uuid::new_v4()).await,
        json!({"decision": "deny", "reason": "unknown_interaction"})
    );
    assert!(
        !db.turns
            .calls()
            .iter()
            .any(|call| matches!(call, TurnCall::Resolve { .. }))
    );
    Ok(())
}

/// Startup expiry abandons each expired row's turn wait with that row's session, oldest first.
#[tokio::test]
async fn serial_db_startup_expiry_abandons_each_row() -> Result<()> {
    let db = Fixture::new().await?;
    let (one, two) = (Uuid::new_v4(), Uuid::new_v4());
    let first = db.create(one, "tool", 300).await?;
    let second = db.create(two, "ask_user", 300).await?;
    assert_eq!(db.store.expire_all_pending().await?.len(), 2);
    let resolves: Vec<TurnCall> = db
        .turns
        .calls()
        .into_iter()
        .filter(|call| matches!(call, TurnCall::Resolve { .. }))
        .collect();
    assert_eq!(
        resolves,
        vec![
            resolved(one, first, WaitResolution::Abandoned),
            resolved(two, second, WaitResolution::Abandoned),
        ]
    );
    Ok(())
}

/// A failed enter fails the create closed with fixed text and leaves no row and no waiter. A
/// failed resolve still wakes the waiter and logs fixed text with the interaction id only.
#[tokio::test]
async fn serial_db_failed_turn_writes_fail_closed_and_log_fixed_text() -> Result<()> {
    const SENTINEL: &str = "sentinel-payload-4c1e";
    let captured = Captured::default();
    let logger = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer({
            let captured = captured.clone();
            move || captured.clone()
        })
        .finish();
    // The current-thread test runtime polls every spawned task on this thread.
    let _logs = tracing::subscriber::set_default(logger);

    let refused = Fixture::new().await?;
    refused.turns.refuse_enter();
    let session = Uuid::new_v4();
    let Err(error) = refused.create(session, "tool", 300).await else {
        anyhow::bail!("create answered Ok with its turn wait refused");
    };
    assert_eq!(
        error.to_string(),
        "pending interaction turn wait could not be entered"
    );
    assert_eq!(refused.store.count_pending(session).await?, 0);
    assert_eq!(refused.store.waiter_count(), 0);

    let db = Fixture::new().await?;
    db.turns.refuse_resolve();
    let payload = json!({"tool_name": "Bash", "arguments": {"command": SENTINEL}});
    let id = db
        .store
        .create(NewInteraction {
            session_id: Uuid::new_v4(),
            kind: "tool",
            provider: "claude",
            tool_name: Some("Bash"),
            payload: &payload,
            timeout_seconds: 300,
        })
        .await?
        .detach();
    let waiter = spawn_waiter(&db.store, id).await;
    assert!(db.store.resolve(id, "approve", None).await?);
    assert_eq!(
        waiter.await?,
        json!({"decision": "approve", "response": null})
    );

    let bytes = captured
        .0
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let logs = String::from_utf8(bytes)?;
    let warning =
        format!("pending interaction turn wait could not be resolved interaction_id={id}");
    assert!(
        logs.lines()
            .any(|line| line.contains("WARN") && line.ends_with(&warning)),
        "the failed turn write is logged as fixed text ending with its interaction id"
    );
    assert!(!logs.contains(SENTINEL), "no log line carries the payload");
    assert!(
        !logs.contains("refused by the test"),
        "no log line carries the reducer's error"
    );
    Ok(())
}

/// The turn gate: while A's enter is paused after its row committed, a supersede by B, a
/// resolve of A and an expire of A all queue on the gate and write nothing. Once released, A is
/// entered, resolved exactly once by whichever settle won, and B is entered last.
#[tokio::test]
async fn serial_db_settles_wait_for_a_paused_enter() -> Result<()> {
    let db = Fixture::new().await?;
    let session = Uuid::new_v4();
    let pause = db.turns.pause(Op::Enter);
    let creating = tokio::spawn(create_on(Arc::clone(&db.store), session, "tool", 300));
    tokio::time::timeout(BOUND, pause.arrived.notified()).await?;
    let first: Uuid = db
        .admin
        .query_one(
            "SELECT id FROM pending_interactions WHERE session_id = $1 AND status = 'pending'",
            &[&session],
        )
        .await?
        .try_get(0)?;

    let superseding = tokio::spawn(create_on(Arc::clone(&db.store), session, "tool", 300));
    let resolving = tokio::spawn({
        let store = Arc::clone(&db.store);
        async move { store.resolve(first, "approve", None).await }
    });
    let expiring = tokio::spawn({
        let store = Arc::clone(&db.store);
        async move { store.expire(first).await }
    });
    until("three callers queued on the turn gate", || {
        db.store.gate_contenders() == 3
    })
    .await?;
    assert_eq!(db.turns.calls(), Vec::new());
    let rows: i64 = db
        .admin
        .query_one(
            "SELECT count(*) FROM pending_interactions WHERE session_id = $1",
            &[&session],
        )
        .await?
        .try_get(0)?;
    assert_eq!(rows, 1, "B's row is not inserted while A holds the gate");

    pause.release.notify_one();
    let held = tokio::time::timeout(BOUND, creating).await???;
    assert_eq!(held.id(), first);
    let second = tokio::time::timeout(BOUND, superseding).await???.detach();
    let resolve_won = tokio::time::timeout(BOUND, resolving).await???;
    tokio::time::timeout(BOUND, expiring).await???;

    let calls = db.turns.calls();
    assert_entered_before_resolved(&calls);
    assert_eq!(calls.len(), 3, "{calls:?}");
    assert_eq!(calls[0], entered(session, WaitKind::Approval, first));
    let winner = if resolve_won {
        WaitResolution::Resumed
    } else {
        WaitResolution::Abandoned
    };
    assert_eq!(calls[1], resolved(session, first, winner));
    assert_eq!(calls[2], entered(session, WaitKind::Approval, second));
    let answer = tokio::time::timeout(BOUND, held.wait()).await?;
    if resolve_won {
        assert_eq!(answer, json!({"decision": "approve", "response": null}));
    } else {
        assert_eq!(answer, json!({"decision": "timeout"}));
    }
    Ok(())
}

/// Startup expiry writes each turn wait before it wakes the waiters: when the reducer is asked,
/// the waiter is still registered.
#[tokio::test]
async fn serial_db_startup_expiry_writes_before_it_wakes() -> Result<()> {
    let db = Fixture::new().await?;
    let id = db.create(Uuid::new_v4(), "tool", 300).await?;
    let waiter = spawn_waiter(&db.store, id).await;
    let seen = Arc::new(Mutex::new(Vec::new()));
    db.turns.observe({
        let seen = Arc::clone(&seen);
        let store = Arc::downgrade(&db.store);
        move |call| {
            if let (TurnCall::Resolve { .. }, Some(store)) = (call, store.upgrade()) {
                seen.lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(store.waiter_count());
            }
        }
    });
    db.store.expire_all_pending().await?;
    assert_eq!(waiter.await?, json!({"decision": "timeout"}));
    assert_eq!(
        *seen.lock().unwrap_or_else(PoisonError::into_inner),
        vec![1]
    );
    Ok(())
}

/// F1: after a timeout whose expire failed, the wait is abandoned by id with the create's
/// session, and a later answer resumes nothing and stores nothing. A supersede of the still
/// pending row then clears the timed-out mark.
#[tokio::test]
async fn serial_db_resolve_after_a_failed_timeout_expire_resumes_nothing() -> Result<()> {
    let db = Fixture::new().await?;
    db.admin
        .batch_execute(
            "CREATE FUNCTION refuse_expiry() RETURNS trigger LANGUAGE plpgsql AS $$ \
             BEGIN IF NEW.status = 'expired' THEN RAISE EXCEPTION 'expiry refused'; END IF; \
             RETURN NEW; END $$; \
             CREATE TRIGGER refuse_expiry BEFORE UPDATE ON pending_interactions \
             FOR EACH ROW EXECUTE FUNCTION refuse_expiry();",
        )
        .await?;
    let session = Uuid::new_v4();
    let id = db.create(session, "tool", 1).await?;
    let answer = tokio::time::timeout(BOUND, db.store.wait(id)).await?;
    assert_eq!(answer, json!({"decision": "timeout"}));
    db.admin
        .batch_execute("DROP TRIGGER refuse_expiry ON pending_interactions")
        .await?;

    assert!(!db.store.resolve(id, "approve", None).await?);
    assert_eq!(db.row(id).await?, pending());
    assert_eq!(
        resolves_of(&db.turns.calls(), id),
        vec![resolved(session, id, WaitResolution::Abandoned)]
    );
    assert_eq!(db.store.timed_out_count(), 1);

    db.create(session, "tool", 300).await?;
    assert_eq!(db.row(id).await?, expired());
    assert_eq!(db.store.timed_out_count(), 0);
    Ok(())
}

/// A settle or create whose caller is dropped mid-write still completes and releases the gate,
/// and an unclaimed `Held` leaves no waiter. Each case uses its own store.
#[tokio::test]
async fn serial_db_a_cancelled_settle_still_completes() -> Result<()> {
    // A resolve dropped while its turn write is paused.
    let db = Fixture::new().await?;
    let session = Uuid::new_v4();
    let held = db.create_held(session, "tool", 300).await?;
    let id = held.id();
    let waiter = tokio::spawn(held.wait());
    tokio::task::yield_now().await;
    let pause = db.turns.pause(Op::Resolve);
    let resolving = tokio::spawn({
        let store = Arc::clone(&db.store);
        async move { store.resolve(id, "approve", None).await }
    });
    tokio::time::timeout(BOUND, pause.arrived.notified()).await?;
    resolving.abort();
    let _ = resolving.await;
    pause.release.notify_one();
    until("the dropped resolve's turn write", || {
        !resolves_of(&db.turns.calls(), id).is_empty()
    })
    .await?;
    assert_eq!(
        resolves_of(&db.turns.calls(), id),
        vec![resolved(session, id, WaitResolution::Resumed)]
    );
    assert_eq!(
        tokio::time::timeout(BOUND, waiter).await??,
        json!({"decision": "approve", "response": null})
    );
    tokio::time::timeout(BOUND, db.create(session, "ask_user", 300)).await??;

    // A create dropped while its enter is paused.
    let db = Fixture::new().await?;
    let session = Uuid::new_v4();
    let pause = db.turns.pause(Op::Enter);
    let creating = tokio::spawn(create_on(Arc::clone(&db.store), session, "tool", 1));
    tokio::time::timeout(BOUND, pause.arrived.notified()).await?;
    creating.abort();
    let _ = creating.await;
    pause.release.notify_one();
    until(
        "the dropped create's enter and its waiter's removal",
        || db.store.waiter_count() == 0 && !db.turns.calls().is_empty(),
    )
    .await?;
    let id: Uuid = db.turns.calls()[0].token().parse()?;
    assert_eq!(
        db.turns.calls(),
        vec![entered(session, WaitKind::Approval, id)]
    );
    until("the dropped create's timeout", || {
        !resolves_of(&db.turns.calls(), id).is_empty()
    })
    .await?;
    assert_eq!(db.row(id).await?, expired());
    assert_eq!(
        resolves_of(&db.turns.calls(), id),
        vec![resolved(session, id, WaitResolution::Abandoned)]
    );

    // A `Held` handed back and dropped unwaited.
    let db = Fixture::new().await?;
    let session = Uuid::new_v4();
    let held = db.create_held(session, "tool", 1).await?;
    let id = held.id();
    drop(held);
    assert_eq!(db.store.waiter_count(), 0);
    until("the unclaimed interaction's timeout", || {
        !resolves_of(&db.turns.calls(), id).is_empty()
    })
    .await?;
    assert_eq!(db.row(id).await?, expired());
    assert_eq!(
        resolves_of(&db.turns.calls(), id),
        vec![resolved(session, id, WaitResolution::Abandoned)]
    );
    Ok(())
}
