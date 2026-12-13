//! The approved-tools write against Python's hold-open union.
//!
//! Expected arrays follow `update_approved_tools` (_session_metadata_update.py:77-87, a sorted JSON
//! array and `updated_at`), the hold-open read and union (hook_hold_open.py:154-159, 185-190, the
//! new key added unnormalized) and `normalize_approved_tool_keys` (tool_approvals.py:156-163).
//! The normalizer here is synthetic.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, ensure};
use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_sessions::approved_tools::add_approved_tool_in;
use serde_json::{Value, json};
use uuid::Uuid;

mod support;

use support::{SESSION, with_fixture, with_session};

/// A `sessions.updated_at` older than any write a case makes.
const SEEDED_AT: &str = "2001-01-01T00:00:00Z";

/// Maps `legacy-<name>` to `<name>`, drops `drop-me`, and keeps any other key.
fn normalize(key: &str) -> Option<String> {
    match key {
        "drop-me" => None,
        _ => Some(key.strip_prefix("legacy-").unwrap_or(key).to_string()),
    }
}

/// Store `approved` (jsonb text, or SQL NULL) on the fixture session with the old `updated_at`.
async fn seed(pool: &Pool, approved: Option<&str>) -> Result<()> {
    pool.transaction(None, async |tx| {
        tx.execute(
            "UPDATE sessions SET approved_tools_json = $2::text::jsonb, \
             updated_at = $3::text::timestamptz WHERE id = $1",
            &[&SESSION, &approved, &SEEDED_AT],
        )
        .await
    })
    .await?;
    Ok(())
}

async fn add(pool: &Pool, session_id: Uuid, key: &str) -> Result<(), TransactionError> {
    pool.transaction(None, async |tx| {
        add_approved_tool_in(tx, session_id, key, &normalize).await
    })
    .await
}

/// The fixture session's stored set, and whether `updated_at` moved past the seed.
async fn stored(pool: &Pool) -> Result<(Option<Value>, bool)> {
    let row = pool
        .transaction(None, async |tx| {
            tx.query_one(
                "SELECT approved_tools_json, updated_at > $2::text::timestamptz \
                 FROM sessions WHERE id = $1",
                &[&SESSION, &SEEDED_AT],
            )
            .await
        })
        .await?;
    Ok((row.try_get(0)?, row.try_get(1)?))
}

#[test]
fn approved_tool_unions_sorted_and_normalized() -> Result<()> {
    with_session("active", async |pool| {
        seed(&pool, Some(r#"["b", "legacy-a", "drop-me"]"#)).await?;
        // The stored keys are normalized; the new key is added as given.
        add(&pool, SESSION, "legacy-c").await?;
        let (approved, moved) = stored(&pool).await?;
        ensure!(
            approved == Some(json!(["a", "b", "legacy-c"])),
            "{approved:?}"
        );
        ensure!(moved, "the write moves updated_at, as Python's does");
        Ok(())
    })
}

#[test]
fn approved_tool_on_null_or_odd_root_starts_empty() -> Result<()> {
    with_session("active", async |pool| {
        let cases = [
            (None, json!(["k"])),
            (Some("{}"), json!(["k"])),
            (Some(r#""x""#), json!(["k"])),
            (Some(r#"[1, "b"]"#), json!(["b", "k"])),
        ];
        for (root, expected) in cases {
            seed(&pool, root).await?;
            add(&pool, SESSION, "k").await?;
            let (approved, moved) = stored(&pool).await?;
            ensure!(approved == Some(expected), "{root:?}: {approved:?}");
            ensure!(moved, "{root:?}: updated_at moves");
        }
        Ok(())
    })
}

#[test]
fn concurrent_approvals_both_persist() -> Result<()> {
    with_fixture("active", async |pool, url| {
        seed(&pool, None).await?;
        let (watcher, connection) = tokio_postgres::connect(url, tokio_postgres::NoTls).await?;
        tokio::spawn(connection);
        let pool = Arc::new(pool);
        let second_pool = Arc::clone(&pool);
        let second = pool
            .transaction(None, async |tx| {
                add_approved_tool_in(tx, SESSION, "k1", &normalize).await?;
                // The second approval starts while this transaction holds the row.
                let mut second =
                    tokio::spawn(async move { add(&second_pool, SESSION, "k2").await });
                let waiting = async {
                    let mut poll = tokio::time::interval(Duration::from_millis(20));
                    loop {
                        poll.tick().await;
                        let waiters: i64 = watcher
                            .query_one(
                                "SELECT count(*) FROM pg_stat_activity \
                                 WHERE wait_event_type = 'Lock' \
                                 AND datname = current_database()",
                                &[],
                            )
                            .await
                            .expect("read pg_stat_activity")
                            .get(0);
                        if waiters > 0 {
                            return;
                        }
                    }
                };
                let waited = tokio::time::timeout(Duration::from_secs(10), async {
                    tokio::select! {
                        _ = &mut second => false,
                        () = waiting => true,
                    }
                })
                .await
                .expect("within 10 s the second approval either ends or waits on the row");
                assert!(
                    waited,
                    "the second approval finished while the first held the row"
                );
                Ok::<_, TransactionError>(second)
            })
            .await?;
        tokio::time::timeout(Duration::from_secs(10), second)
            .await
            .expect("the second approval ends once the first commits")??;
        let (approved, _) = stored(&pool).await?;
        ensure!(approved == Some(json!(["k1", "k2"])), "{approved:?}");
        Ok(())
    })
}

#[test]
fn approved_tool_for_unknown_session_changes_nothing() -> Result<()> {
    with_session("active", async |pool| {
        seed(&pool, Some(r#"["b"]"#)).await?;
        let unknown = Uuid::from_u128(0x32000000000040008000000000000009);
        add(&pool, unknown, "k").await?;
        let (approved, moved) = stored(&pool).await?;
        ensure!(approved == Some(json!(["b"])), "{approved:?}");
        ensure!(!moved, "the fixture session is untouched");
        Ok(())
    })
}
