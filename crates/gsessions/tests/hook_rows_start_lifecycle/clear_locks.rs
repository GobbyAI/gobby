//! A verified clear locks its predecessor and its successor. It must not deadlock with a message
//! between the two, whose foreign key checks take the same rows in either order, or with a
//! writer that locks both rows in ID order.

use std::sync::Arc;

use anyhow::{Context, Result};
use gobby_core::postgres_pool::Pool;
use gobby_sessions::clear_lineage::{VerifiedClearSuccessor, bind_verified_clear_successor};
use gobby_sessions::hook_rows::run_hook::{RunConversation, RunHook, RunRow, VerifiedRun};
use gobby_sessions::hook_rows::{HookRegistration, HookRows, RegistrationParent};
use gobby_sessions::mutate::StatusSink;
use tokio_postgres::Client;
use uuid::Uuid;

use super::ghost_locks::{LIMIT, MESSAGE, lock_waits, messages, others};
use super::support::{MACHINE, PROJECT, SESSION, with_fixture};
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

#[test]
fn crossing_messages_are_both_stored() -> Result<()> {
    with_fixture("active", async |pool, url| {
        let others = others(url)?;
        let mut holder = others.get().await?;
        let first = others.get().await?;
        let observer = others.get().await?;
        let second = pool.get().await?;
        seed(&pool, &observer, SUCCESSOR).await?;

        // Park both inserts in the trigger while their foreign-key locks are held.
        let update = holder.transaction().await?;
        update
            .execute(
                "UPDATE sessions SET updated_at = NOW() WHERE id IN ($1, $2)",
                &[&SESSION, &SUCCESSOR],
            )
            .await?;
        let release = async {
            lock_waits(&observer, 2).await?;
            update.commit().await?;
            anyhow::Ok(())
        };
        let (a_to_b, b_to_a, released) = tokio::time::timeout(LIMIT, async {
            tokio::join!(
                first.execute(MESSAGE, &[&SESSION, &SUCCESSOR]),
                second.execute(MESSAGE, &[&SUCCESSOR, &SESSION]),
                release
            )
        })
        .await
        .context("the crossing messages did not finish")?;
        released?;
        let states = [a_to_b, b_to_a]
            .map(|insert| insert.map_err(|error| error.code().map(|code| code.code().to_owned())));
        assert_eq!(
            (states, messages(&observer).await?),
            ([Ok(1), Ok(1)], 2),
            "insert rows or SQLSTATE, and stored rows"
        );
        Ok(())
    })
}

#[test]
fn parallel_messages_to_and_from_one_session_are_all_stored() -> Result<()> {
    with_fixture("active", async |pool, url| {
        let others = others(url)?;
        let observer = others.get().await?;
        seed(&pool, &observer, SUCCESSOR).await?;
        observer
            .execute(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status)
             VALUES ($1, 'second-peer', $2, 'codex', $3, 'active')",
                &[&LOWER, &MACHINE, &PROJECT],
            )
            .await?;
        let pool = &pool;
        let send = |from: Uuid, to: Uuid| async move {
            let client = pool.get().await?;
            anyhow::Ok(client.execute(MESSAGE, &[&from, &to]).await)
        };
        let (a, b, c, d) = tokio::time::timeout(LIMIT, async {
            tokio::try_join!(
                send(SESSION, SUCCESSOR),
                send(SESSION, LOWER),
                send(SUCCESSOR, SESSION),
                send(LOWER, SESSION)
            )
        })
        .await
        .context("parallel fan-in and fan-out did not finish")??;
        let states = [a, b, c, d]
            .map(|insert| insert.map_err(|error| error.code().map(|code| code.code().to_owned())));
        assert_eq!(
            (states, messages(&observer).await?),
            ([Ok(1), Ok(1), Ok(1), Ok(1)], 4)
        );
        Ok(())
    })
}

#[test]
fn verified_registration_refuses_a_replaced_conversation_without_deadlocking() -> Result<()> {
    with_fixture("active", async |pool, url| {
        let others = others(url)?;
        let mut holder = others.get().await?;
        let sender = others.get().await?;
        let observer = others.get().await?;
        seed(&pool, &observer, SUCCESSOR).await?;
        let run = Uuid::new_v4();
        observer
            .execute(
                "INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id,
                                     provider, prompt) VALUES ($1, $2, $3, $4, 'codex', 'fixture')",
                &[&run, &MACHINE, &SESSION, &SUCCESSOR],
            )
            .await?;
        observer
            .execute(
                "UPDATE sessions SET agent_run_id = $2 WHERE id = $1",
                &[&SUCCESSOR, &run],
            )
            .await?;
        let conversation = "new-clear-thread";
        let status: StatusSink = Arc::new(|_| {});
        let hooks = HookRows::new(&pool, &status, None, MACHINE);
        let admitted = hooks
            .run_row(RunHook {
                reported: RunConversation {
                    by: VerifiedRun {
                        run,
                        token_session: SUCCESSOR,
                    },
                    source: "codex",
                    conversation,
                },
                project: PROJECT,
                machine: MACHINE,
                chooses: false,
                start: None,
                process: None,
            })
            .await?;
        assert!(matches!(admitted, RunRow::Allowed));

        // The conversation changes hands after admission. Registration must refuse its old owner.
        observer
            .execute(
                "UPDATE sessions SET external_id = 'moved-child' WHERE id = $1",
                &[&SUCCESSOR],
            )
            .await?;
        observer
            .execute(
                "UPDATE sessions SET external_id = $2 WHERE id = $1",
                &[&SESSION, &conversation],
            )
            .await?;
        let gate = holder.transaction().await?;
        gate.execute(
            "UPDATE sessions SET updated_at = NOW() WHERE id = $1",
            &[&SUCCESSOR],
        )
        .await?;
        let registration = hooks.register_session(HookRegistration {
            external_id: conversation,
            source: "codex",
            project_id: Some(PROJECT),
            machine_id: Some(MACHINE),
            parent: RegistrationParent::Infer,
            transcript_path: None,
            git_branch: None,
            project_path: None,
            terminal_context: None,
            workflow_name: None,
            agent_depth: 1,
            sandbox_enabled: None,
        });
        let send = async {
            lock_waits(&observer, 1).await?;
            anyhow::Ok(sender.execute(MESSAGE, &[&SUCCESSOR, &SESSION]).await)
        };
        let release = async {
            lock_waits(&observer, 2).await?;
            gate.commit().await?;
            anyhow::Ok(())
        };
        let (registered, sent, released) =
            tokio::time::timeout(LIMIT, async { tokio::join!(registration, send, release) })
                .await
                .context("the verified registration and crossing message did not finish")?;
        released?;
        let sent = sent?.map_err(|error| error.code().map(|code| code.code().to_owned()));
        assert_eq!(
            (
                registered.is_err(),
                hooks.run_refused(),
                sent,
                messages(&observer).await?
            ),
            (true, true, Ok(1), 1)
        );
        Ok(())
    })
}
