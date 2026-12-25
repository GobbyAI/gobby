//! Rows for keying the open tool error count by tool call id (#27021 D2). A failed call
//! replayed with its call id is counted once; the session remembers its last 64 counted ids.
//!
//! Python counterpart: `track_tool_outcome` (src/gobby/hooks/tool_error_tracker.py:378) adds one
//! on every failed delivery, so Python's replay counts again (python-differences row A2).

use gobby_core::postgres_pool::Pool;
use gobby_workflows::event::{HookEvent, HookEventType, SessionSource};
use gobby_workflows::evidence::tool_errors::track_tool_outcome;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{fixture_pool, fixture_runtime, migrated_database, seed_step_fixture};

const OWNER: Uuid = Uuid::from_u128(280);
const OTHER: Uuid = Uuid::from_u128(281);
const CALL: &str = "toolu-failed-1";

/// A Bash outcome on one target, keyed by `call` (the door's request id) when given.
fn outcome(call: Option<&str>, failed: bool) -> HookEvent {
    let mut event = crate::driver_cases::event(SessionSource::Codex);
    event.event_type = HookEventType::AfterTool;
    event.data = json!({
        "tool_name": "Bash",
        "tool_input": {"command": "cargo test -p fixture"},
        "tool_output": if failed { "test failed" } else { "test passed" },
    })
    .as_object()
    .expect("fixture event object")
    .clone();
    event.metadata.insert("is_failure".into(), json!(failed));
    event.lifecycle.request_id = call.map(str::to_owned);
    event
}

async fn track(pool: &Pool, session: Uuid, call: Option<&str>, failed: bool) {
    track_tool_outcome(pool, session, &outcome(call, failed))
        .await
        .expect("track the tool outcome");
}

/// The session's open tool error records.
async fn errors(pool: &Pool, session: Uuid) -> Value {
    let client = pool.get().await.expect("fixture client");
    let row = client
        .query_opt(
            "SELECT variables::text FROM session_variables WHERE session_id = $1",
            &[&session],
        )
        .await
        .expect("read stored variables");
    row.map(|row| {
        serde_json::from_str::<Value>(&row.get::<_, String>(0)).expect("parse stored variables")
    })
    .map_or(Value::Null, |variables| {
        variables["open_tool_errors"].clone()
    })
}

async fn count(pool: &Pool, session: Uuid) -> Value {
    errors(pool, session).await[0]["count"].clone()
}

/// The isolated hub with the owner's session (K2: a missing DATABASE_URL fails the row).
fn hub() -> (gobby_test_support::database::RunDatabase, Pool) {
    let db = migrated_database().expect("K2: hub rows need DATABASE_URL; they fail, never skip");
    seed_step_fixture(db.url(), OWNER);
    let pool = fixture_pool(db.url());
    (db, pool)
}

/// R3. A failed call replayed with its call id leaves count 1; a second failing call id on the
/// same target counts 2 (guard); the success clear stays idempotent (guard). R5: the first
/// failure, whose call id nothing carries, counts once.
#[test]
fn isolated_replayed_failure_counts_once() {
    let (_db, pool) = hub();
    fixture_runtime().block_on(async {
        track(&pool, OWNER, Some(CALL), true).await;
        assert_eq!(
            count(&pool, OWNER).await,
            1,
            "R5 guard: the first failure counts"
        );

        track(&pool, OWNER, Some(CALL), true).await;
        assert_eq!(
            count(&pool, OWNER).await,
            1,
            "the replay of {CALL} counted again"
        );

        track(&pool, OWNER, Some("toolu-failed-2"), true).await;
        assert_eq!(
            count(&pool, OWNER).await,
            2,
            "guard: a new failing call counts"
        );
        track(&pool, OWNER, Some("toolu-passed-3"), false).await;
        assert_eq!(
            errors(&pool, OWNER).await,
            json!([]),
            "guard: success clears"
        );
        track(&pool, OWNER, Some("toolu-passed-3"), false).await;
        assert_eq!(
            errors(&pool, OWNER).await,
            json!([]),
            "guard: the clear is idempotent"
        );
    });
}

/// R3 guard. Failures without a call id each count, as in Python.
#[test]
fn isolated_failures_without_a_call_id_each_count() {
    let (_db, pool) = hub();
    fixture_runtime().block_on(async {
        track(&pool, OWNER, None, true).await;
        track(&pool, OWNER, None, true).await;
        assert_eq!(count(&pool, OWNER).await, 2);
    });
}

/// R3b (lead 617f041b). After 65 distinct failing call ids the 65th evicted the oldest: a replay
/// of the first counts again, and a replay of the 65th does not.
#[test]
fn isolated_window_of_counted_call_ids_holds_the_last_64() {
    let (_db, pool) = hub();
    fixture_runtime().block_on(async {
        let ids: Vec<String> = (0..65)
            .map(|index| format!("toolu-window-{index}"))
            .collect();
        for id in &ids {
            track(&pool, OWNER, Some(id), true).await;
        }
        assert_eq!(count(&pool, OWNER).await, 65, "guard: 65 distinct failures");

        track(&pool, OWNER, Some(&ids[0]), true).await;
        assert_eq!(
            count(&pool, OWNER).await,
            66,
            "guard: the evicted first id counts again"
        );
        track(&pool, OWNER, Some(&ids[64]), true).await;
        assert_eq!(
            count(&pool, OWNER).await,
            66,
            "the replay of the 65th id, still in the window, counted again"
        );
    });
}

/// S2 (23402). Another session that counted the same call id suppresses nothing here.
#[test]
fn isolated_another_sessions_counted_call_id_suppresses_nothing() {
    let (_db, pool) = hub();
    fixture_runtime().block_on(async {
        pool.get()
            .await
            .expect("fixture client")
            .execute(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num)
                 SELECT $2, 'tool-error-other', machine_id, source, project_id, 2
                 FROM sessions WHERE id = $1",
                &[&OWNER, &OTHER],
            )
            .await
            .expect("seed the other session");
        track(&pool, OTHER, Some(CALL), true).await;
        assert_eq!(count(&pool, OTHER).await, 1);

        track(&pool, OWNER, Some(CALL), true).await;
        assert_eq!(
            count(&pool, OWNER).await,
            1,
            "{OTHER}'s counted {CALL} suppressed this session's failure"
        );
    });
}
