//! Every write that can make an ended session live again takes the session's variable lock
//! before its row. A variable writer holds that lock from its read to its write, so a revive
//! that skipped it could change the variables in between.

mod support;

use std::pin::pin;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::postgres_pool::{Pool, Transaction};
use gobby_core::session_variables::SessionVariableMutation;
use gobby_sessions::end_status::{EndDisposition, end_session_status_in};
use gobby_sessions::hook_rows::resume::{HookResumeRebind, ResumeOwner};
use gobby_sessions::hook_rows::{
    HookMutationScope, HookRegistration, HookRows, HookSessionPatch, RegistrationParent,
};
use gobby_sessions::mutate::StatusSink;
use gobby_sessions::register::{Registration, register_session_in};
use serde_json::{Value, json};
use support::{MACHINE, PROJECT, SESSION, with_session};
use tokio::sync::oneshot;
use uuid::Uuid;

const SCOPE: HookMutationScope = HookMutationScope {
    machine_id: MACHINE,
    project_id: PROJECT,
};
const PARENT_PID: u32 = 4300;
const PARENT_CREATE_TIME: f64 = 1_700_000_000.5;

fn context() -> Value {
    json!({"parent_pid": PARENT_PID, "parent_create_time": PARENT_CREATE_TIME, "tty": "/dev/fixture"})
}

/// Revives the session, stored as `ended`, while a variable writer holds its lock, and checks
/// that the revive waits without the row and then leaves the session `live`.
fn takes_the_variable_lock_first(
    ended: &str,
    live: &str,
    revive: impl AsyncFnOnce(&Pool, &HookRows<'_>) -> Result<()>,
) -> Result<()> {
    behind_a_variable_writer(
        ended,
        async |_| Ok(()),
        async |pool, rows| {
            revive(pool, rows).await?;
            let stored: String = pool
                .get()
                .await?
                .query_one("SELECT status FROM sessions WHERE id = $1", &[&SESSION])
                .await?
                .get(0);
            ensure!(stored == live, "the session is {stored}, not {live}");
            Ok(())
        },
    )
}

/// Runs `revive` against the session, stored as `ended`, while a variable writer holds its
/// lock. Once the revive waits, and holds no session row, the writer runs `write` and commits.
fn behind_a_variable_writer(
    ended: &str,
    write: impl AsyncFnOnce(&Transaction<'_>) -> Result<()>,
    revive: impl AsyncFnOnce(&Pool, &HookRows<'_>) -> Result<()>,
) -> Result<()> {
    with_session(ended, async |pool| {
        pool.get()
            .await?
            .execute("UPDATE sessions SET terminal_context = $1", &[&context()])
            .await?;
        let status: StatusSink = Arc::new(|_| {});
        let rows = HookRows::new(&pool, &status, None, MACHINE);
        let (locked, ready) = oneshot::channel();
        let key = SessionVariableMutation {
            session_id: SESSION,
        };
        let mut writer = pin!(pool.transaction(Some(&key), async |tx| -> Result<()> {
            // A dropped receiver only means that the revive has already failed.
            let _ = locked.send(());
            for _ in 0..1000 {
                let revive_waits: bool = tx
                    .query_one(
                        "SELECT EXISTS (SELECT 1 FROM pg_locks
                             WHERE NOT granted AND pg_backend_pid() = ANY (pg_blocking_pids(pid)))",
                        &[],
                    )
                    .await?
                    .get(0);
                if revive_waits {
                    tx.execute(
                        "SELECT 1 FROM sessions WHERE id = $1 FOR NO KEY UPDATE NOWAIT",
                        &[&SESSION],
                    )
                    .await
                    .context("the waiting revive holds the session row")?;
                    return write(tx).await;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            bail!("the revive neither finished nor waited")
        }));
        let mut revive = pin!(async {
            ready.await?;
            revive(&pool, &rows).await
        });
        tokio::select! {
            biased;
            revived = &mut revive => {
                revived.context("the revive")?;
                bail!("the revive did not take the variable lock");
            }
            wrote = &mut writer => wrote.context("the variable writer")?,
        }
        revive.await.context("the revive")
    })
}

async fn register(rows: &HookRows<'_>, project_id: Option<Uuid>) -> Result<()> {
    let id = registered(rows, project_id).await?;
    ensure!(id == Some(SESSION), "registered {id:?}");
    Ok(())
}

async fn registered(rows: &HookRows<'_>, project_id: Option<Uuid>) -> Result<Option<Uuid>> {
    let id = rows
        .register_session(HookRegistration {
            external_id: "fixture-session",
            source: "codex",
            project_id,
            machine_id: Some(MACHINE),
            parent: RegistrationParent::Infer,
            transcript_path: None,
            git_branch: None,
            project_path: None,
            terminal_context: None,
            workflow_name: None,
            agent_depth: 0,
            sandbox_enabled: None,
        })
        .await?;
    Ok(id)
}

#[test]
fn hook_activity() -> Result<()> {
    takes_the_variable_lock_first("expired", "active", async |_, rows| {
        ensure!(rows.confirm_activity_in_project(SESSION, PROJECT).await?);
        Ok(())
    })
}

#[test]
fn a_hook_status_on_a_completed_session() -> Result<()> {
    takes_the_variable_lock_first("completed", "idle", async |_, rows| {
        let row = rows.update_status_if_non_terminal(SESSION, "idle").await?;
        ensure!(row.is_some(), "no row");
        Ok(())
    })
}

#[test]
fn a_session_patch_that_names_a_status() -> Result<()> {
    takes_the_variable_lock_first("completed", "active", async |_, rows| {
        let patch = HookSessionPatch {
            status: Some("active"),
            ..HookSessionPatch::default()
        };
        ensure!(rows.update(SESSION, patch).await?.is_some(), "no row");
        Ok(())
    })
}

#[test]
fn an_explicit_resume() -> Result<()> {
    takes_the_variable_lock_first("expired", "active", async |_, rows| {
        let context = context();
        let row = rows
            .rebind_resumed_terminal(HookResumeRebind {
                session_id: SESSION,
                observed_owner: ResumeOwner {
                    parent_pid: PARENT_PID,
                    parent_create_time: Some(PARENT_CREATE_TIME),
                },
                scope: SCOPE,
                target_project_id: PROJECT,
                source: "codex",
                observed_external_id: "fixture-session",
                transcript_path: None,
                terminal_context: context.as_object(),
                workflow_name: None,
                agent_depth: 0,
                sandbox_enabled: None,
            })
            .await?;
        ensure!(row.is_some(), "the resume was refused");
        Ok(())
    })
}

#[test]
fn a_registration_in_the_sessions_project() -> Result<()> {
    takes_the_variable_lock_first("completed", "active", async |_, rows| {
        register(rows, Some(PROJECT)).await
    })
}

#[test]
fn a_registration_that_moves_the_session() -> Result<()> {
    takes_the_variable_lock_first("completed", "active", async |pool, rows| {
        let target = Uuid::new_v4();
        pool.get()
            .await?
            .execute(
                "INSERT INTO projects (id, name) VALUES ($1, 'synthetic-target')",
                &[&target],
            )
            .await?;
        register(rows, Some(target)).await
    })
}

#[test]
fn a_registration_that_names_no_project() -> Result<()> {
    takes_the_variable_lock_first("completed", "active", async |_, rows| {
        register(rows, None).await
    })
}

#[test]
fn a_registration_whose_session_is_deleted_while_it_waits() -> Result<()> {
    behind_a_variable_writer(
        "completed",
        async |tx| {
            let deleted = tx
                .execute("DELETE FROM sessions WHERE id = $1", &[&SESSION])
                .await?;
            ensure!(deleted == 1, "deleted {deleted} rows");
            Ok(())
        },
        async |pool, rows| {
            let id = registered(rows, Some(PROJECT))
                .await?
                .context("the hook got no session")?;
            ensure!(id != SESSION, "the deleted session came back");
            let stored: String = pool
                .get()
                .await?
                .query_one("SELECT status FROM sessions WHERE id = $1", &[&id])
                .await?
                .get(0);
            ensure!(stored == "active", "the new session is {stored}");
            Ok(())
        },
    )
}

#[test]
fn a_registration_whose_moving_session_is_renamed_while_it_waits() -> Result<()> {
    behind_a_variable_writer(
        "completed",
        async |tx| {
            let renamed = tx
                .execute(
                    "UPDATE sessions SET external_id = 'synthetic-renamed' WHERE id = $1",
                    &[&SESSION],
                )
                .await?;
            ensure!(renamed == 1, "renamed {renamed} rows");
            Ok(())
        },
        async |pool, rows| {
            let target = Uuid::new_v4();
            pool.get()
                .await?
                .execute(
                    "INSERT INTO projects (id, name) VALUES ($1, 'synthetic-target')",
                    &[&target],
                )
                .await?;
            let id = registered(rows, Some(target)).await?;
            ensure!(place(pool).await? == (PROJECT, "completed".to_owned()));
            ensure!(id.is_some_and(|id| id != SESSION), "registered {id:?}");
            Ok(())
        },
    )
}

/// The project and the status of the fixture's session.
async fn place(pool: &Pool) -> Result<(Uuid, String)> {
    let row = pool
        .get()
        .await?
        .query_one(
            "SELECT project_id, status FROM sessions WHERE id = $1",
            &[&SESSION],
        )
        .await?;
    Ok((row.get(0), row.get(1)))
}

#[test]
fn a_registration_transaction_whose_session_moves_while_it_waits() -> Result<()> {
    let elsewhere = Uuid::new_v4();
    behind_a_variable_writer(
        "completed",
        async |tx| {
            tx.execute(
                "INSERT INTO projects (id, name) VALUES ($1, 'synthetic-elsewhere')",
                &[&elsewhere],
            )
            .await?;
            let moved = tx
                .execute(
                    "UPDATE sessions SET project_id = $2 WHERE id = $1",
                    &[&SESSION, &elsewhere],
                )
                .await?;
            ensure!(moved == 1, "moved {moved} rows");
            Ok(())
        },
        async |pool, _| {
            let registration = Registration {
                external_id: "fixture-session",
                source: "codex",
                machine_id: MACHINE,
                project_id: PROJECT,
                transcript_path: None,
                git_branch: None,
                parent_session_id: None,
                agent_run_id: None,
                agent_depth: 0,
                sandbox_enabled: None,
                sandbox_policy_hash: None,
            };
            let attempt = async || {
                pool.transaction(None, async |tx| -> Result<_> {
                    Ok(register_session_in(tx, &registration).await?.id)
                })
                .await
            };
            let refused = attempt().await.err().context("the first registration")?;
            let refused: DomainError = refused.downcast()?;
            ensure!(refused.class() == DomainErrorClass::Internal, "{refused}");
            ensure!(place(pool).await? == (elsewhere, "completed".to_owned()));
            let holders: i64 = pool
                .get()
                .await?
                .query_one(
                    "SELECT count(*) FROM sessions WHERE external_id = 'fixture-session'",
                    &[],
                )
                .await?
                .get(0);
            ensure!(holders == 1, "{holders} sessions hold the identity");
            ensure!(attempt().await? == SESSION);
            ensure!(place(pool).await? == (PROJECT, "active".to_owned()));
            Ok(())
        },
    )
}

#[test]
fn a_compact_end_of_a_completed_session() -> Result<()> {
    takes_the_variable_lock_first("completed", "awaiting_handoff", async |pool, _| {
        pool.transaction(None, async |tx| -> Result<()> {
            let status: StatusSink = Arc::new(|_| {});
            end_session_status_in(tx, SESSION, SCOPE, EndDisposition::Compact, status).await?;
            Ok(())
        })
        .await
    })
}
