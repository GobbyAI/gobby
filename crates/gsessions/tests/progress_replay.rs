//! Rows for keying `loop_progress` writes by tool call id (#27021 D1). A detached replay of a
//! tool hook delivers the same call again; each kind of row is written once per call id.
//!
//! Python counterpart: `ProgressTracker.record_event` (src/gobby/autonomous/progress_tracker.py
//! :339) inserts on every delivery, so Python's replay repeats the insert (python-differences
//! row A2).

mod support;

use std::time::Duration;

use anyhow::{Result, bail};
use chrono::{DateTime, TimeDelta, Utc};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_sessions::progress::hook_tools::{record_tool_completion, record_tool_start};
use gobby_sessions::progress::{
    ProgressEvent, classify_tool_call, classify_tool_start, record_event,
};
use serde_json::{Value, json};
use support::{MACHINE, PROJECT, SESSION, with_fixture, with_session};
use uuid::Uuid;

const CALL: &str = "toolu-replayed-1";
const OTHER: Uuid = Uuid::from_u128(0x32000000000040008000000000000011);
const STREAK: Uuid = Uuid::from_u128(0x32000000000040008000000000000012);
const HELD: Uuid = Uuid::from_u128(0x32000000000040008000000000000013);
const FREE: Uuid = Uuid::from_u128(0x32000000000040008000000000000014);
const STARVED: Uuid = Uuid::from_u128(0x32000000000040008000000000000015);
const FED: Uuid = Uuid::from_u128(0x32000000000040008000000000000016);
const TWICE: Uuid = Uuid::from_u128(0x32000000000040008000000000000017);
const CUT: Uuid = Uuid::from_u128(0x32000000000040008000000000000018);
const LATE: Uuid = Uuid::from_u128(0x32000000000040008000000000000019);
const LOST: Uuid = Uuid::from_u128(0x3200000000004000800000000000001a);

/// How long a write that nothing should hold up may take before the row calls it held up.
const UNHELD: Duration = Duration::from_secs(10);

/// A second session row on the fixture's machine and project.
async fn session(pool: &Pool, id: Uuid, seq: i32) -> Result<()> {
    pool.get()
        .await?
        .execute(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status)
             VALUES ($1, $2, $3, 'codex', $4, $5, 'active')",
            &[&id, &id.to_string(), &MACHINE, &PROJECT, &seq],
        )
        .await?;
    Ok(())
}

/// The session's `loop_progress` row counts, one per progress type, in type order.
async fn counts(pool: &Pool, session: Uuid) -> Result<Vec<(String, i64)>> {
    let rows = pool
        .get()
        .await?
        .query(
            "SELECT progress_type, COUNT(*) FROM loop_progress WHERE session_id = $1
             GROUP BY progress_type ORDER BY progress_type",
            &[&session],
        )
        .await?;
    Ok(rows.iter().map(|row| (row.get(0), row.get(1))).collect())
}

async fn total(pool: &Pool, session: Uuid) -> Result<i64> {
    Ok(counts(pool, session).await?.iter().map(|(_, n)| n).sum())
}

fn bash() -> Value {
    json!({"tool_input": {"command": "cargo check"}, "tool_output": "Finished"})
}

/// One start and one completion of `call`.
async fn deliver(pool: &Pool, session: Uuid, call: Option<&str>) -> Result<()> {
    let data = bash();
    record_tool_start(Some(pool), session, "Bash", &data, call).await;
    record_tool_completion(Some(pool), session, "Bash", &data, call).await?;
    Ok(())
}

fn at(seconds: i64) -> Result<DateTime<Utc>> {
    Ok(
        DateTime::parse_from_rfc3339("2026-12-20T00:00:00+00:00")?.with_timezone(&Utc)
            + TimeDelta::seconds(seconds),
    )
}

/// A completed passive wait (`wait_for_agent` through the proxy), as the hook classifies it.
fn passive(seconds: i64) -> Result<ProgressEvent> {
    let wait = json!({"tool_name": "wait_for_agent"});
    Ok(classify_tool_call(
        "mcp__gobby__call_tool",
        &wait,
        &json!({"outcome": "replied"}),
        at(seconds)?,
    ))
}

/// A completed call that is not a passive wait; it resets the streak.
fn active(seconds: i64) -> Result<ProgressEvent> {
    Ok(classify_tool_call(
        "Bash",
        &json!({"command": "cargo check"}),
        &json!("Finished"),
        at(seconds)?,
    ))
}

/// R1. The same tool call delivered twice with one call id leaves one start row and one
/// completion row. Python: progress_tracker.py:339 and :472 insert per delivery.
#[test]
fn a_replayed_tool_call_records_one_start_and_one_completion() -> Result<()> {
    with_session("active", async |pool| {
        deliver(&pool, SESSION, Some(CALL)).await?;
        let once = counts(&pool, SESSION).await?;
        assert_eq!(
            once.iter().map(|(_, n)| *n).collect::<Vec<_>>(),
            [1, 1],
            "guard: the original delivery writes one start and one completion: {once:?}"
        );

        deliver(&pool, SESSION, Some(CALL)).await?;

        assert_eq!(
            counts(&pool, SESSION).await?,
            once,
            "the replay with call id {CALL} wrote again"
        );
        Ok(())
    })
}

/// R1 guards. Two different call ids leave two rows of each kind, and so do two deliveries with
/// no call id (unkeyed, as in Python). R5: a call id no row carries records once.
#[test]
fn distinct_or_absent_call_ids_each_record() -> Result<()> {
    with_session("active", async |pool| {
        deliver(&pool, SESSION, Some("toolu-first")).await?;
        assert_eq!(
            total(&pool, SESSION).await?,
            2,
            "R5: a new call id records once"
        );
        deliver(&pool, SESSION, Some("toolu-second")).await?;
        assert_eq!(
            total(&pool, SESSION).await?,
            4,
            "a second call id records again"
        );
        deliver(&pool, SESSION, None).await?;
        deliver(&pool, SESSION, None).await?;
        assert_eq!(
            total(&pool, SESSION).await?,
            8,
            "deliveries without a call id each record"
        );
        Ok(())
    })
}

/// S2 (23402). Another session's rows with the same call id suppress nothing here.
#[test]
fn another_sessions_call_id_suppresses_nothing() -> Result<()> {
    with_session("active", async |pool| {
        session(&pool, OTHER, 10).await?;
        deliver(&pool, OTHER, Some(CALL)).await?;
        deliver(&pool, SESSION, Some(CALL)).await?;
        assert_eq!(total(&pool, OTHER).await?, 2);
        assert_eq!(
            total(&pool, SESSION).await?,
            2,
            "{OTHER}'s rows for {CALL} suppressed this session's"
        );
        Ok(())
    })
}

/// R2 and K5. A replayed passive-wait completion neither advances nor resets the streak: its
/// returned details carry no consecutive_passive_waits, and it returns the stored row's
/// recorded_at. A replayed active completion does not reset the streak either.
#[test]
fn a_replayed_completion_leaves_the_passive_wait_streak_alone() -> Result<()> {
    with_session("active", async |pool| {
        session(&pool, STREAK, 11).await?;
        let first = record_event(&pool, STREAK, Some("wait-1"), passive(0)?).await?;
        assert_eq!(first.details["consecutive_passive_waits"], 1, "guard");

        let replay = record_event(&pool, STREAK, Some("wait-1"), passive(5)?).await?;
        assert_eq!(
            replay.recorded_at, first.recorded_at,
            "K5: the replay returns the stored row's recorded_at"
        );
        assert_eq!(
            replay.details.get("consecutive_passive_waits"),
            None,
            "the replay stamped a streak"
        );
        let next = record_event(&pool, STREAK, Some("wait-2"), passive(10)?).await?;
        assert_eq!(
            next.details["consecutive_passive_waits"], 2,
            "the replay advanced the streak"
        );

        record_event(&pool, STREAK, Some("bash-1"), active(15)?).await?;
        let restarted = record_event(&pool, STREAK, Some("wait-3"), passive(20)?).await?;
        assert_eq!(
            restarted.details["consecutive_passive_waits"], 1,
            "guard: reset"
        );
        record_event(&pool, STREAK, Some("bash-1"), active(25)?).await?;
        let kept = record_event(&pool, STREAK, Some("wait-4"), passive(30)?).await?;
        assert_eq!(
            kept.details["consecutive_passive_waits"], 2,
            "the replayed active completion reset the streak"
        );
        assert_eq!(total(&pool, STREAK).await?, 5, "one row per call id");
        Ok(())
    })
}

/// S3 and K1. The stored call id is matched exactly: ids that match one another only as LIKE
/// patterns (`%`, `_`, `\`), a row whose details are not JSON, and a row that carries the id in
/// another field all leave the new id recorded; an exact repeat of each records nothing.
#[test]
fn call_ids_match_exactly_never_as_patterns() -> Result<()> {
    with_session("active", async |pool| {
        let client = pool.get().await?;
        for details in ["not json: ab%cd ab_cd", r#"{"note": "ab%cd"}"#] {
            client
                .execute(
                    "INSERT INTO loop_progress (session_id, progress_type, details, recorded_at)
                     VALUES ($1, 'tool_started', $2, now())",
                    &[&SESSION, &details],
                )
                .await?;
        }
        drop(client);
        let ids = [
            "abXcd", "ab%cd", "abYcd", "ab_cd", "abcd", r"ab\cd", r"ab\%cd",
        ];
        let start = |index: i64| -> Result<ProgressEvent> {
            Ok(classify_tool_start(
                "Bash",
                &json!({"command": "ls"}),
                at(index)?,
            ))
        };
        for (index, id) in (0..).zip(ids) {
            record_event(&pool, SESSION, Some(id), start(index)?).await?;
        }
        assert_eq!(
            total(&pool, SESSION).await?,
            9,
            "guard: each lookalike id records beside the two seeded rows"
        );

        for (index, id) in (100..).zip(ids) {
            record_event(&pool, SESSION, Some(id), start(index)?).await?;
        }
        assert_eq!(
            total(&pool, SESSION).await?,
            9,
            "an exact repeat of a lookalike id wrote again"
        );
        Ok(())
    })
}

/// Connections beside the pool under test.
fn others(url: &str) -> Result<Pool> {
    Ok(Pool::build(
        url,
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-test-progress".into(),
            acquire_timeout: UNHELD,
        },
    )?)
}

/// L1. A write that waits for its session's locked row holds up no other session's write, and
/// once the row is released it completes with its own session's streak.
#[test]
fn a_held_session_row_holds_up_no_other_session() -> Result<()> {
    with_fixture("active", async |pool, url| {
        session(&pool, HELD, 12).await?;
        session(&pool, FREE, 13).await?;
        let first = record_event(&pool, HELD, Some("held-1"), passive(0)?).await?;
        assert_eq!(first.details["consecutive_passive_waits"], 1, "guard");

        let others = others(url)?;
        let holder = others.get().await?;
        let observer = others.get().await?;
        holder.batch_execute("BEGIN").await?;
        holder
            .query_one("SELECT id FROM sessions WHERE id = $1 FOR UPDATE", &[&HELD])
            .await?;

        let held = record_event(&pool, HELD, Some("held-2"), passive(5)?);
        tokio::pin!(held);
        tokio::select! {
            biased;
            done = &mut held => bail!("guard: the write passed the held row: {done:?}"),
            waits = async {
                while observer
                    .query_one(
                        "SELECT count(*) FROM pg_stat_activity
                         WHERE datname = current_database()
                           AND cardinality(pg_blocking_pids(pid)) > 0",
                        &[],
                    )
                    .await?
                    .get::<_, i64>(0)
                    < 1
                {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                Ok::<_, anyhow::Error>(())
            } => waits?,
        }

        let free = record_event(&pool, FREE, Some("free-1"), passive(10)?);
        let Ok(free) = tokio::time::timeout(UNHELD, free).await else {
            panic!("the held row of {HELD} held up the write of {FREE}");
        };
        assert_eq!(free?.details["consecutive_passive_waits"], 1);

        holder.batch_execute("ROLLBACK").await?;
        let held = held.await?;
        assert_eq!(
            held.details["consecutive_passive_waits"], 2,
            "the released write lost its session's streak"
        );
        assert_eq!(total(&pool, HELD).await?, 2);
        assert_eq!(total(&pool, FREE).await?, 1);
        Ok(())
    })
}

/// L2. A write that waits for a connection holds up no other session's write that has one.
#[test]
fn a_write_without_a_connection_holds_up_no_other_session() -> Result<()> {
    with_fixture("active", async |pool, url| {
        session(&pool, STARVED, 14).await?;
        session(&pool, FED, 15).await?;
        let others = others(url)?;
        let taken = (pool.get().await?, pool.get().await?);

        let starved = record_event(&pool, STARVED, Some("starved-1"), passive(0)?);
        tokio::pin!(starved);
        tokio::select! {
            biased;
            done = &mut starved => bail!("guard: the write needed no connection: {done:?}"),
            () = async {
                while pool.status().waiting < 1 {
                    tokio::task::yield_now().await;
                }
            } => {}
        }

        let fed = record_event(&others, FED, Some("fed-1"), passive(5)?);
        let Ok(fed) = tokio::time::timeout(UNHELD, fed).await else {
            panic!("{STARVED}'s wait for a connection held up the write of {FED}");
        };
        assert_eq!(fed?.details["consecutive_passive_waits"], 1);

        drop(taken);
        assert_eq!(starved.await?.details["consecutive_passive_waits"], 1);
        Ok(())
    })
}

/// L4. A passive wait cancelled while it waits for a connection gives up its place, holds no
/// connection, and leaves the streak as it was.
#[test]
fn a_cancelled_write_leaves_the_streak_alone() -> Result<()> {
    with_session("active", async |pool| {
        session(&pool, CUT, 17).await?;
        let first = record_event(&pool, CUT, Some("cut-1"), passive(0)?).await?;
        assert_eq!(first.details["consecutive_passive_waits"], 1, "guard");

        let taken = (pool.get().await?, pool.get().await?);
        tokio::select! {
            biased;
            done = record_event(&pool, CUT, Some("cut-2"), passive(5)?) => {
                bail!("guard: the write needed no connection: {done:?}")
            }
            () = async {
                while pool.status().waiting < 1 {
                    tokio::task::yield_now().await;
                }
            } => {}
        }
        assert_eq!(pool.status().waiting, 0, "the cancelled write still waits");
        drop(taken);
        drop((pool.get().await?, pool.get().await?));

        let next = record_event(&pool, CUT, Some("cut-3"), passive(10)?).await?;
        assert_eq!(next.details["consecutive_passive_waits"], 2);
        assert_eq!(
            total(&pool, CUT).await?,
            2,
            "the cancelled write stored a row"
        );
        Ok(())
    })
}

/// L5. A write that hits its limit leaves the streak as it was, whether it was held by the
/// session's locked row or by the write ahead of it, and whether it would have raised the streak
/// or reset it. The session's next write counts on.
#[test]
fn a_write_past_its_limit_leaves_the_streak_alone() -> Result<()> {
    with_fixture("active", async |pool, url| {
        session(&pool, LATE, 18).await?;
        let first = record_event(&pool, LATE, Some("late-1"), passive(0)?).await?;
        assert_eq!(first.details["consecutive_passive_waits"], 1, "guard");

        let others = others(url)?;
        let holder = others.get().await?;
        for reset_leads in [false, true] {
            holder.batch_execute("BEGIN").await?;
            holder
                .query_one("SELECT id FROM sessions WHERE id = $1 FOR UPDATE", &[&LATE])
                .await?;
            let raise = record_event(&pool, LATE, Some("late-2"), passive(5)?);
            let reset = record_event(&pool, LATE, Some("late-3"), active(6)?);
            // The one polled first takes the streak lock and waits for the row, the other for it.
            let both = async {
                if reset_leads {
                    let (reset, raise) = tokio::join!(biased; reset, raise);
                    (raise, reset)
                } else {
                    tokio::join!(biased; raise, reset)
                }
            };
            let both = pool
                .capture_fence()
                .with_transaction_limit(Duration::from_secs(1))
                .scope(both);
            let Ok((raise, reset)) = tokio::time::timeout(UNHELD, both).await else {
                panic!("a held write of {LATE} waits without a limit");
            };
            assert!(raise.is_err(), "guard: a write passed the held row");
            assert!(reset.is_err(), "guard: a write passed the held row");
            holder.batch_execute("ROLLBACK").await?;
        }
        assert_eq!(total(&pool, LATE).await?, 1, "a cut write stored a row");

        let next = record_event(&pool, LATE, Some("late-4"), passive(10)?).await?;
        assert_eq!(next.details["consecutive_passive_waits"], 2);
        Ok(())
    })
}

/// A completion that a replay can still store is reported. One whose session is gone is only
/// logged, because no replay can store it.
#[test]
fn only_a_completion_a_replay_can_store_is_reported() -> Result<()> {
    with_fixture("active", async |pool, url| {
        session(&pool, LOST, 19).await?;
        let data = json!({"tool_output": "done"});
        let others = others(url)?;
        let holder = others.get().await?;
        holder.batch_execute("BEGIN").await?;
        holder
            .query_one("SELECT id FROM sessions WHERE id = $1 FOR UPDATE", &[&LOST])
            .await?;
        let held = pool
            .capture_fence()
            .with_transaction_limit(Duration::from_secs(1))
            .scope(record_tool_completion(
                Some(&pool),
                LOST,
                "Read",
                &data,
                Some("lost-1"),
            ));
        let Ok(held) = tokio::time::timeout(UNHELD, held).await else {
            panic!("a held completion of {LOST} waits without a limit");
        };
        assert!(
            held.is_err(),
            "a completion past its limit was not reported"
        );
        holder.batch_execute("ROLLBACK").await?;

        record_tool_completion(Some(&pool), LOST, "Read", &data, Some("lost-1")).await?;
        assert_eq!(total(&pool, LOST).await?, 1, "the replay stored no row");

        holder
            .execute("DELETE FROM sessions WHERE id = $1", &[&LOST])
            .await?;
        record_tool_completion(Some(&pool), LOST, "Read", &data, Some("lost-2")).await?;
        assert_eq!(total(&pool, LOST).await?, 0, "guard: the session is gone");
        Ok(())
    })
}

/// L3 guard. One call delivered twice at the same time is stored once and counted once.
#[test]
fn one_call_delivered_twice_at_once_records_once() -> Result<()> {
    with_session("active", async |pool| {
        session(&pool, TWICE, 16).await?;
        let (one, two) = tokio::join!(
            record_event(&pool, TWICE, Some(CALL), passive(0)?),
            record_event(&pool, TWICE, Some(CALL), passive(5)?),
        );
        assert_eq!(one?.recorded_at, two?.recorded_at, "both return one row");
        assert_eq!(total(&pool, TWICE).await?, 1);

        let next = record_event(&pool, TWICE, Some("wait-next"), passive(10)?).await?;
        assert_eq!(
            next.details["consecutive_passive_waits"], 2,
            "the doubled call counted twice"
        );
        Ok(())
    })
}
