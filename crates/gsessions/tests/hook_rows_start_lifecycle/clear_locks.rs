//! A verified clear locks its predecessor and its successor. It must not deadlock with a message
//! between the two, whose foreign key checks take the same rows in either order, or with a
//! writer that locks both rows in ID order.

use std::sync::Arc;

use anyhow::{Context, Result};
use gobby_core::postgres_pool::Pool;
use gobby_sessions::clear_lineage::{VerifiedClearSuccessor, bind_verified_clear_successor};
use gobby_sessions::mutate::StatusSink;
use tokio_postgres::Client;
use uuid::Uuid;

use super::ghost_locks::{LIMIT, MESSAGE, lock_waits, messages, others};
use super::support::{SESSION, with_fixture};
use super::{EXTERNAL, NoClaims, SCOPE, SUCCESSOR, TARGET, set_up_terminal};

/// A successor whose ID sorts before its predecessor's.
const LOWER: Uuid = Uuid::from_u128(0x32000000000040008000000000000000);

/// Makes [`SESSION`] an active predecessor and `successor` its later session on the same
/// process. Removes every message.
async fn seed(pool: &Pool, client: &Client, successor: Uuid) -> Result<()> {
    set_up_terminal(pool).await?;
    client
        .batch_execute(&format!(
            "UPDATE sessions SET status = 'active' WHERE id = '{SESSION}';
             DELETE FROM inter_session_messages;
             DELETE FROM sessions WHERE id = '{successor}';
             INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num,
                                   status, session_type, terminal_context, created_at)
             SELECT '{successor}', 'new-clear-thread', machine_id, source, project_id, 10,
                    'active', session_type, terminal_context, created_at + interval '1 second'
             FROM sessions WHERE id = '{SESSION}'"
        ))
        .await?;
    Ok(())
}

/// The predecessor's status after the clear, or the error.
async fn clear(pool: &Pool, successor: Uuid) -> Result<Option<String>, String> {
    let status: StatusSink = Arc::new(|_| {});
    bind_verified_clear_successor(
        pool,
        VerifiedClearSuccessor {
            scope: SCOPE,
            source: TARGET.source,
            predecessor_id: SESSION,
            predecessor_external_id: EXTERNAL,
            successor_id: successor,
            successor_external_id: "new-clear-thread",
        },
        &NoClaims,
        &status,
    )
    .await
    .map(|row| row.and_then(|row| row.status))
    .map_err(|error| format!("{error:?}"))
}

#[test]
fn a_verified_clear_does_not_deadlock_with_messages_between_its_sessions() -> Result<()> {
    with_fixture("active", async |pool, url| {
        let others = others(url)?;
        let mut holder = others.get().await?;
        let sender = others.get().await?;
        let observer = others.get().await?;
        let mut found = Vec::new();
        for (label, from, to) in [
            ("successor to predecessor", SUCCESSOR, SESSION),
            ("predecessor to successor", SESSION, SUCCESSOR),
        ] {
            seed(&pool, &observer, SUCCESSOR).await?;
            // An ordinary update of the successor stops the clear between its two rows. It does
            // not stop a foreign key check.
            let update = holder.transaction().await?;
            update
                .execute(
                    "UPDATE sessions SET updated_at = NOW() WHERE id = $1",
                    &[&SUCCESSOR],
                )
                .await?;
            let send = async {
                lock_waits(&observer, 1).await?;
                anyhow::Ok(sender.execute(MESSAGE, &[&from, &to]).await)
            };
            let release = async {
                lock_waits(&observer, 2).await?;
                update.commit().await?;
                anyhow::Ok(())
            };
            let (retired, sent, released) = tokio::time::timeout(LIMIT, async {
                tokio::join!(clear(&pool, SUCCESSOR), send, release)
            })
            .await
            .with_context(|| format!("{label}: the clear and the message did not end"))?;
            released?;
            let refused = sent?.err().and_then(|error| error.code().cloned());
            found.push((label, retired, refused, messages(&observer).await?));
        }
        let expired = Ok(Some("expired".to_owned()));
        assert!(
            found.iter().all(|(_, retired, refused, stored)| {
                *retired == expired && refused.is_none() && *stored == 1
            }),
            "(direction, predecessor status, message refusal, messages): {found:#?}"
        );
        Ok(())
    })
}

#[test]
fn a_verified_clear_locks_its_sessions_in_id_order() -> Result<()> {
    with_fixture("active", async |pool, url| {
        let others = others(url)?;
        let mut holder = others.get().await?;
        let observer = others.get().await?;
        seed(&pool, &observer, LOWER).await?;
        let lock = "SELECT 1 FROM sessions WHERE id = $1 FOR NO KEY UPDATE";
        let writer = holder.transaction().await?;
        writer.execute(lock, &[&LOWER]).await?;
        let second = async {
            lock_waits(&observer, 1).await?;
            let locked = writer.execute(lock, &[&SESSION]).await;
            writer.rollback().await?;
            anyhow::Ok(locked.err().and_then(|error| error.code().cloned()))
        };
        let (retired, refused) =
            tokio::time::timeout(LIMIT, async { tokio::join!(clear(&pool, LOWER), second) })
                .await
                .context("the clear and the writer did not end")?;
        assert_eq!(
            (retired, refused?),
            (Ok(Some("expired".to_owned())), None),
            "(predecessor status, the writer's refusal)"
        );
        Ok(())
    })
}
