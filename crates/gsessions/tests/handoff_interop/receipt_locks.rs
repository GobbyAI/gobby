//! A compact receipt locks the authored session and its continuation. A message insert checks
//! foreign keys on the same two rows, in either order, and must not deadlock with it.

use std::time::Duration;

use anyhow::{Context, Result};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_sessions::handoff_dispatch::{
    ClaimSite, DeliveryClaim, claim_staged_compact, receipt_staged_compact,
};
use serde_json::json;
use tokio_postgres::Client;
use uuid::Uuid;

use super::support::{MACHINE, PROJECT, SESSION, with_fixture};

/// Sorts after [`SESSION`], so the receipt locks it second.
const CONTINUATION: Uuid = Uuid::from_u128(0x32000000000040008000000000000071);
const LIMIT: Duration = Duration::from_secs(20);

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

/// A handoff staged on [`SESSION`] and claimed for delivery.
async fn claimed_handoff(pool: &Pool) -> Result<DeliveryClaim> {
    let handoff = Uuid::new_v4();
    let attempt = handoff.simple().to_string();
    let client = pool.get().await?;
    client
        .execute(
            "INSERT INTO session_handoffs (id, session_id, payload_version, current_state,
                 next_steps_json, what_was_accomplished_json, key_decisions_json,
                 problems_encountered_json, what_didnt_work_json, blockers_json, notes_json,
                 references_json, rendered_markdown, content_sha256, authored_at)
             VALUES ($1, $2, 1, 'fixture', '[\"Continue\"]', '[]', '[]', '[]', '[]', '[]', '[]',
                 '[]', 'fixture', repeat('0', 64), NOW())",
            &[&handoff, &SESSION],
        )
        .await?;
    client
        .execute(
            "UPDATE session_variables SET variables = $2 WHERE session_id = $1",
            &[
                &SESSION,
                &json!({"set_handoff_pending": {
                    "attempt_id": attempt, "clear_session": false, "handoff_record_id": handoff,
                }}),
            ],
        )
        .await?;
    drop(client);
    claim_staged_compact(pool, SESSION, &attempt, Uuid::new_v4(), ClaimSite::Stop)
        .await?
        .context("the staged attempt is claimed")
}

#[test]
fn a_compact_receipt_does_not_deadlock_with_message_inserts() -> Result<()> {
    with_fixture("active", async |pool, url| {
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
        observer
            .execute(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status)
                 VALUES ($1, 'continuation', $2, 'codex', $3, 12, 'active')",
                &[&CONTINUATION, &MACHINE, &PROJECT],
            )
            .await?;
        for (from, to) in [(CONTINUATION, SESSION), (SESSION, CONTINUATION)] {
            let claim = claimed_handoff(&pool).await?;
            // An ordinary update of the continuation stops the receipt between its two rows.
            // It does not stop a foreign key check.
            let update = holder.transaction().await?;
            update
                .execute(
                    "UPDATE sessions SET updated_at = NOW() WHERE id = $1",
                    &[&CONTINUATION],
                )
                .await?;
            let send = async {
                lock_waits(&observer, 1).await?;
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
            let (received, sent) = tokio::time::timeout(LIMIT, async {
                tokio::join!(receipt_staged_compact(&pool, &claim, CONTINUATION), send)
            })
            .await
            .context("the receipt and the message insert did not end")?;
            let refused = sent?.err().and_then(|error| error.code().cloned());
            assert_eq!(
                (received.map_err(|error| format!("{error:?}")), refused),
                (Ok(true), None),
                "(receipt, message refusal) for a message from {from} to {to}"
            );
        }
        Ok(())
    })
}
