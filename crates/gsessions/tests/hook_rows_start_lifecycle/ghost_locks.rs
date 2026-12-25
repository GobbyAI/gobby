//! A compact start scans the later terminal rows of its machine for ghosts. A message insert
//! checks foreign keys on two of the same rows, in either order, and must not deadlock with it.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_sessions::hook_rows::{HookRows, start_refresh::CompactRefresh};
use gobby_sessions::mutate::StatusSink;
use serde_json::json;
use tokio::sync::Notify;
use tokio_postgres::Client;
use tokio_postgres::error::SqlState;
use uuid::Uuid;

use super::support::{MACHINE, SESSION, with_fixture};
use super::{TARGET, set_up_terminal, start_target};

/// The later rows, in the order the scan reads them.
const FIRST: Uuid = Uuid::from_u128(0x32000000000040008000000000000081);
const LAST: Uuid = Uuid::from_u128(0x32000000000040008000000000000082);
const LIMIT: Duration = Duration::from_secs(20);

/// The process of [`SESSION`], which makes an empty later row its ghost, and another one.
const OWN: i32 = 73;
const OTHER: i32 = 74;

/// Waits until `count` connections of this test's database wait for a lock.
async fn lock_waits(observer: &Client, count: i64) -> Result<()> {
    while observer
        .query_one(
            "SELECT count(*) FROM pg_stat_activity
             WHERE datname = current_database() AND cardinality(pg_blocking_pids(pid)) > 0",
            &[],
        )
        .await?
        .get::<_, i64>(0)
        < count
    {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    Ok(())
}

/// Makes the later rows anew, each empty and on its process, and removes every message.
async fn later_rows(client: &Client, first: i32, last: i32) -> Result<()> {
    client
        .execute("DELETE FROM inter_session_messages", &[])
        .await?;
    client
        .execute(
            "DELETE FROM sessions WHERE id IN ($1, $2)",
            &[&FIRST, &LAST],
        )
        .await?;
    for (id, seconds, process) in [(FIRST, 1, first), (LAST, 2, last)] {
        client
            .execute(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num,
                                       status, session_type, terminal_context, created_at)
                 SELECT $2, 'later-' || $3::int, machine_id, source, project_id, seq_num + $3,
                        'active', 'terminal', $4, created_at + make_interval(secs => $3)
                 FROM sessions WHERE id = $1",
                &[
                    &SESSION,
                    &id,
                    &seconds,
                    &json!({"parent_pid": process, "parent_create_time": 11, "tty": "/dev/fixture"}),
                ],
            )
            .await?;
    }
    Ok(())
}

async fn stored(client: &Client, id: Uuid) -> Result<bool> {
    Ok(client
        .query_one(
            "SELECT EXISTS (SELECT 1 FROM sessions WHERE id = $1)",
            &[&id],
        )
        .await?
        .get(0))
}

/// Runs a compact start of [`SESSION`] against one message in each direction between it and a
/// later row, and between two later rows, all on `process`. Answers what went wrong.
async fn compact_against_messages(pool: &Pool, url: &str, process: i32) -> Result<Vec<String>> {
    let others = Pool::build(
        url,
        PoolSettings {
            max_size: 3,
            application_name: "gobby-gdaemon-test-sessions".into(),
            acquire_timeout: Duration::from_secs(10),
        },
    )?;
    let mut holder = others.get().await?;
    let sender = others.get().await?;
    let observer = others.get().await?;
    let status: StatusSink = Arc::new(|_| {});
    let rows = HookRows::new(pool, &status, None, MACHINE);
    let mut faults = Vec::new();
    for (label, from, to) in [
        ("last to current", LAST, SESSION),
        ("current to last", SESSION, LAST),
        ("last to first", LAST, FIRST),
        ("first to last", FIRST, LAST),
    ] {
        set_up_terminal(pool).await?;
        later_rows(&observer, process, process).await?;
        // An ordinary update of the last row stops a scan that locks it, with every earlier
        // row locked. It does not stop a foreign key check.
        let update = holder.transaction().await?;
        update
            .execute(
                "UPDATE sessions SET updated_at = NOW() WHERE id = $1",
                &[&LAST],
            )
            .await?;
        let ended = Notify::new();
        let compact = async {
            let compact = rows.refresh_compact_start(start_target(TARGET), None).await;
            ended.notify_one();
            compact
        };
        let send = async {
            tokio::select! {
                waits = lock_waits(&observer, 1) => waits?,
                () = ended.notified() => {}
            }
            let insert = async {
                sender
                    .execute(
                        "INSERT INTO inter_session_messages
                         (id, from_session, to_session, content, priority, sent_at,
                          message_type, metadata_json)
                         VALUES (gen_random_uuid(), $1, $2, 'fixture', 'normal', NOW(),
                          'message', NULL)",
                        &[&from, &to],
                    )
                    .await
            };
            tokio::pin!(insert);
            let sent = tokio::select! {
                sent = &mut insert => Some(sent),
                waits = lock_waits(&observer, 2) => {
                    waits?;
                    None
                }
            };
            update.commit().await?;
            anyhow::Ok(match sent {
                Some(sent) => sent,
                None => insert.await,
            })
        };
        let (compact, sent) = tokio::time::timeout(LIMIT, async { tokio::join!(compact, send) })
            .await
            .with_context(|| format!("{label}: the compact start and the message did not end"))?;
        let refused = sent?.err().and_then(|error| error.code().cloned());
        // A message to a ghost may find it deleted. No other refusal is right.
        let answered = match (&compact, &refused) {
            (Ok(CompactRefresh::Activated(_)), None) => true,
            (Ok(CompactRefresh::Activated(_)), Some(code)) => {
                process == OWN && *code == SqlState::FOREIGN_KEY_VIOLATION
            }
            (Ok(CompactRefresh::Conflict), None) => process == OWN,
            _ => false,
        };
        let messages: i64 = observer
            .query_one("SELECT count(*) FROM inter_session_messages", &[])
            .await?
            .get(0);
        if !answered || messages != i64::from(refused.is_none()) {
            faults.push(format!(
                "{label}: compact {compact:?}, message refusal {refused:?}, {messages} stored"
            ));
        }
    }
    Ok(faults)
}

#[test]
fn a_compact_start_does_not_deadlock_with_messages_of_unrelated_sessions() -> Result<()> {
    with_fixture("active", async |pool, url| {
        let faults = compact_against_messages(&pool, url, OTHER).await?;
        assert!(faults.is_empty(), "{faults:#?}");
        Ok(())
    })
}

#[test]
fn a_compact_start_does_not_deadlock_with_messages_of_its_ghosts() -> Result<()> {
    with_fixture("active", async |pool, url| {
        let faults = compact_against_messages(&pool, url, OWN).await?;
        assert!(faults.is_empty(), "{faults:#?}");
        Ok(())
    })
}

#[test]
fn a_compact_start_removes_its_ghost_and_leaves_an_unrelated_row() -> Result<()> {
    with_fixture("active", async |pool, _| {
        set_up_terminal(&pool).await?;
        let client = pool.get().await?;
        later_rows(&client, OWN, OTHER).await?;
        let status: StatusSink = Arc::new(|_| {});
        let compact = HookRows::new(&pool, &status, None, MACHINE)
            .refresh_compact_start(start_target(TARGET), None)
            .await?;
        assert!(
            matches!(compact, CompactRefresh::Activated(_)),
            "{compact:?}"
        );
        assert!(!stored(&client, FIRST).await?, "the ghost stays");
        assert!(stored(&client, LAST).await?, "the unrelated row is gone");
        Ok(())
    })
}
