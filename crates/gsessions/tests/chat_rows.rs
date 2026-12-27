//! Pair A. Exercise the row locks and the real transaction's post-commit callbacks.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_core::session_variables::SessionVariableMutation;
use gobby_sessions::chat_rows::{activate, approve, clear, lock_turn_row, read, read_for_prepare};
use gobby_sessions::events::StatusEffects;
use gobby_sessions::model::SessionRow;
use gobby_sessions::mutate::{StatusSink, status_effect_sink};
use serde_json::{Value, json};
use uuid::Uuid;

mod support;
use support::{PROJECT, SESSION, with_fixture, with_session};

const LIMIT: Duration = Duration::from_secs(10);
const KEY: &str = "Read";

#[path = "chat_rows/clear.rs"]
mod clear_cases;

#[test]
fn turn_row_accepts_every_live_owner_status_for_the_current_provider() -> Result<()> {
    with_session("active", async |pool| {
        as_chat(&pool).await?;
        for status in [
            "active",
            "paused",
            "waiting",
            "idle",
            "interrupted",
            "awaiting_input",
            "awaiting_approval",
            "awaiting_handoff",
        ] {
            pool.transaction(None, async |tx| {
                tx.execute(
                    "UPDATE sessions SET status = $2 WHERE id = $1",
                    &[&SESSION, &status],
                )
                .await?;
                Ok::<_, TransactionError>(())
            })
            .await?;
            let row = pool
                .transaction(None, async |tx| {
                    lock_turn_row(tx, SESSION, PROJECT, "codex").await
                })
                .await?
                .unwrap_or_else(|| {
                    panic!("current web chat row with {status} must permit a turn write")
                });
            assert_eq!(row.id, SESSION);
            assert_eq!(row.status.as_deref(), Some(status));
        }
        Ok(())
    })
}

#[test]
fn turn_row_refuses_non_chat_foreign_provider_and_ended_rows() -> Result<()> {
    with_session("active", async |pool| {
        let non_chat = pool
            .transaction(None, async |tx| {
                lock_turn_row(tx, SESSION, PROJECT, "codex").await
            })
            .await?;
        assert!(non_chat.is_none());
        as_chat(&pool).await?;
        for (session, project, provider) in [
            (Uuid::nil(), PROJECT, "codex"),
            (SESSION, Uuid::nil(), "codex"),
            (SESSION, PROJECT, "claude"),
        ] {
            let row = pool
                .transaction(None, async |tx| {
                    lock_turn_row(tx, session, project, provider).await
                })
                .await?;
            assert!(row.is_none(), "foreign or missing session row");
        }
        for status in [
            Some("completed"),
            Some("expired"),
            Some("deleted"),
            Some("cancelled"),
            Some("closed"),
            None,
            Some("unrecognized"),
        ] {
            pool.transaction(None, async |tx| {
                tx.execute(
                    "UPDATE sessions SET status = $2 WHERE id = $1",
                    &[&SESSION, &status],
                )
                .await?;
                Ok::<_, TransactionError>(())
            })
            .await?;
            let row = pool
                .transaction(None, async |tx| {
                    lock_turn_row(tx, SESSION, PROJECT, "codex").await
                })
                .await?;
            assert!(row.is_none(), "ineligible session with status {status:?}");
        }
        Ok(())
    })
}

#[test]
fn turn_row_waits_for_variables_before_locking_the_session() -> Result<()> {
    with_fixture("active", async |pool, url| {
        as_chat(&pool).await?;
        let (observer, connection) = tokio_postgres::connect(url, tokio_postgres::NoTls).await?;
        let connection = tokio::spawn(connection);
        let pool = Arc::new(pool);
        let worker = pool.clone();
        let task = pool
            .transaction(None, async |tx| {
                tx.acquire_lock(&SessionVariableMutation {
                    session_id: SESSION,
                })
                .await?;
                let mut task = tokio::spawn(async move {
                    worker
                        .transaction(None, async |tx| {
                            lock_turn_row(tx, SESSION, PROJECT, "codex").await
                        })
                        .await
                });
                let waited = tokio::time::timeout(LIMIT, async {
                    tokio::select! {
                        _ = &mut task => false,
                        () = wait_for_advisory_waiter(&observer) => true,
                    }
                })
                .await
                .expect("turn write must reach the variables lock");
                assert!(
                    waited,
                    "turn write returned before the variables key was released"
                );
                observer
                    .query_one(
                        "SELECT id FROM sessions WHERE id = $1 FOR UPDATE NOWAIT",
                        &[&SESSION],
                    )
                    .await
                    .expect("turn write holds no session row lock yet");
                Ok::<_, TransactionError>(task)
            })
            .await?;
        assert!(tokio::time::timeout(LIMIT, task).await???.is_some());
        drop(observer);
        connection.await??;
        Ok(())
    })
}

async fn wait_for_advisory_waiter(observer: &tokio_postgres::Client) {
    let mut tick = tokio::time::interval(Duration::from_millis(20));
    loop {
        tick.tick().await;
        let row = observer
            .query_one(
                "SELECT EXISTS(SELECT 1 FROM pg_locks l JOIN pg_stat_activity a \
                 ON a.pid = l.pid WHERE a.datname = current_database() \
                 AND l.locktype = 'advisory' AND NOT l.granted)",
                &[],
            )
            .await
            .expect("observe advisory lock waiters");
        if row.get::<_, bool>(0) {
            return;
        }
    }
}

#[test]
fn turn_row_holds_the_session_without_blocking_a_foreign_key_insert() -> Result<()> {
    with_fixture("active", async |pool, url| {
        as_chat(&pool).await?;
        let (observer, connection) = tokio_postgres::connect(url, tokio_postgres::NoTls).await?;
        let connection = tokio::spawn(connection);
        observer.batch_execute("SET lock_timeout = '2s'").await?;
        let lock_sql = "SELECT id FROM sessions WHERE id = $1 FOR UPDATE NOWAIT";
        pool.transaction(None, async |tx| {
            let row = lock_turn_row(tx, SESSION, PROJECT, "codex").await?;
            let conflicting_lock = observer.query_one(lock_sql, &[&SESSION]).await;
            assert_eq!(
                conflicting_lock.err().and_then(|error| error.code().cloned()),
                Some(tokio_postgres::error::SqlState::LOCK_NOT_AVAILABLE),
                "the turn transaction must hold the session row lock"
            );
            assert!(row.is_some());
            let inserted = observer
                .execute(
                    "INSERT INTO pending_interactions (id, session_id, kind, provider, payload_json) \
                     VALUES ($1, $2, 'approval', 'codex', '{}'::jsonb)",
                    &[&Uuid::new_v4(), &SESSION],
                )
                .await
                .expect("the session row lock must admit foreign key checks");
            assert_eq!(inserted, 1);
            Ok::<_, TransactionError>(())
        })
        .await?;
        assert_eq!(
            observer
                .query_one(lock_sql, &[&SESSION])
                .await?
                .get::<_, Uuid>(0),
            SESSION
        );
        drop(observer);
        connection.await??;
        Ok(())
    })
}

#[test]
fn turn_row_rechecks_the_status_after_the_row_lock_wait() -> Result<()> {
    with_fixture("active", async |pool, url| {
        as_chat(&pool).await?;
        let (mut observer, connection) =
            tokio_postgres::connect(url, tokio_postgres::NoTls).await?;
        let connection = tokio::spawn(connection);
        let pool = Arc::new(pool);
        for (status, allowed) in [("active", true), ("expired", false)] {
            let blocker = observer.transaction().await?;
            blocker
                .execute(
                    "UPDATE sessions SET status = $2 WHERE id = $1",
                    &[&SESSION, &status],
                )
                .await?;
            let worker = pool.clone();
            let mut turn = tokio::spawn(async move {
                worker
                    .transaction(None, async |tx| {
                        lock_turn_row(tx, SESSION, PROJECT, "codex").await
                    })
                    .await
            });
            let waited = tokio::time::timeout(LIMIT, async {
                tokio::select! {
                    _ = &mut turn => false,
                    () = async {
                        let mut tick = tokio::time::interval(Duration::from_millis(20));
                        loop {
                            tick.tick().await;
                            let row = blocker.query_one(
                                "SELECT EXISTS (SELECT FROM pg_stat_activity WHERE datname = current_database() \
                                 AND pg_backend_pid() = ANY(pg_blocking_pids(pid)))",
                                &[],
                            ).await.expect("observe the row lock waiter");
                            if row.get::<_, bool>(0) {
                                break;
                            }
                        }
                    } => true,
                }
            }).await.expect("turn must reach the row lock");
            assert!(waited, "turn completed while the session row was locked");
            blocker.commit().await?;
            assert_eq!(
                tokio::time::timeout(LIMIT, turn).await???.is_some(),
                allowed
            );
        }
        drop(observer);
        connection.await??;
        Ok(())
    })
}

async fn as_chat(pool: &Pool) -> Result<()> {
    pool.transaction(None, async |tx| {
        tx.execute(
            "UPDATE sessions SET session_type = 'web_chat' WHERE id = $1",
            &[&SESSION],
        )
        .await?;
        Ok::<_, TransactionError>(())
    })
    .await?;
    Ok(())
}

async fn stored(pool: &Pool) -> Result<(String, Option<Value>)> {
    let row = pool
        .transaction(None, async |tx| {
            tx.query_one(
                "SELECT status, approved_tools_json FROM sessions WHERE id = $1",
                &[&SESSION],
            )
            .await
        })
        .await?;
    Ok((row.get(0), row.get(1)))
}

fn capture() -> (StatusSink, Arc<Mutex<Vec<StatusEffects>>>) {
    let events = Arc::new(Mutex::new(Vec::new()));
    let recorded = events.clone();
    let sink = Arc::new(move |effect| recorded.lock().unwrap().push(effect));
    (sink, events)
}

#[test]
fn read_is_confined_to_web_chat_and_project() -> Result<()> {
    with_session("active", async |pool| {
        let other = Uuid::new_v4();
        pool.transaction(None, async |tx| {
            assert!(read(tx, SESSION, PROJECT).await?.is_none());
            Ok::<_, TransactionError>(())
        })
        .await?;
        as_chat(&pool).await?;
        pool.transaction(None, async |tx| {
            assert!(read(tx, SESSION, other).await?.is_none());
            assert!(read(tx, other, PROJECT).await?.is_none());
            let row = read(tx, SESSION, PROJECT).await?.expect("stored chat");
            assert_eq!(row.id, SESSION);
            assert_eq!(row.project_id, PROJECT);
            Ok::<_, TransactionError>(())
        })
        .await?;
        Ok(())
    })
}

#[test]
fn approval_refuses_wrong_owner_and_ended_rows() -> Result<()> {
    for status in [
        "active",
        "expired",
        "deleted",
        "cancelled",
        "closed",
        "completed",
    ] {
        with_session(status, async |pool| {
            let other = Uuid::new_v4();
            let before = stored(&pool).await?;
            pool.transaction(None, async |tx| {
                assert!(!approve(tx, SESSION, PROJECT, KEY).await?);
                Ok::<_, TransactionError>(())
            })
            .await?;
            as_chat(&pool).await?;
            for (session, project) in [(SESSION, other), (other, PROJECT)] {
                let approved = pool
                    .transaction(None, async |tx| approve(tx, session, project, KEY).await)
                    .await?;
                assert!(!approved);
            }
            if status != "active" {
                let approved = pool
                    .transaction(None, async |tx| approve(tx, SESSION, PROJECT, KEY).await)
                    .await?;
                assert!(!approved);
            }
            assert_eq!(stored(&pool).await?, before);
            Ok(())
        })?;
    }
    Ok(())
}

#[test]
fn activation_commits_before_notifications_and_approval() -> Result<()> {
    for status in ["expired", "cancelled", "closed", "completed"] {
        with_session(status, async |pool| {
            as_chat(&pool).await?;
            let (publish, events) = capture();
            let transitions = Arc::new(Mutex::new(Vec::new()));
            let recorded = transitions.clone();
            let sink = status_effect_sink(publish, move |op, params| {
                recorded.lock().unwrap().push((op, params));
            });
            pool.transaction(None, async |tx| {
                assert!(activate(tx, SESSION, PROJECT, None, sink.clone()).await?);
                assert!(events.lock().unwrap().is_empty());
                assert!(transitions.lock().unwrap().is_empty());
                Ok::<_, TransactionError>(())
            })
            .await?;
            assert_eq!(stored(&pool).await?.0, "active");
            {
                let transitions = transitions.lock().unwrap();
                assert_eq!(transitions.len(), 1);
                assert_eq!(transitions[0].1["status"], "active");
            }
            {
                let events = events.lock().unwrap();
                assert_eq!(events.len(), 1);
                assert_eq!(events[0].event, "session_updated");
                let transition = events[0].transition.as_ref().unwrap();
                assert_eq!(transition.session_id, SESSION);
                assert_eq!(transition.project_id, PROJECT);
                assert_eq!(transition.status, "active");
            }
            pool.transaction(None, async |tx| {
                assert!(activate(tx, SESSION, PROJECT, None, sink).await?);
                assert!(approve(tx, SESSION, PROJECT, KEY).await?);
                Ok::<_, TransactionError>(())
            })
            .await?;
            assert_eq!(events.lock().unwrap().len(), 1);
            assert_eq!(transitions.lock().unwrap().len(), 1);
            assert_eq!(stored(&pool).await?.1, Some(json!([KEY])));
            Ok(())
        })?;
    }
    Ok(())
}

#[test]
fn refused_activation_emits_nothing() -> Result<()> {
    with_session("deleted", async |pool| {
        let (sink, events) = capture();
        pool.transaction(None, async |tx| {
            assert!(!activate(tx, SESSION, PROJECT, None, sink.clone()).await?);
            Ok::<_, TransactionError>(())
        })
        .await?;
        as_chat(&pool).await?;
        pool.transaction(None, async |tx| {
            assert!(!activate(tx, SESSION, Uuid::new_v4(), None, sink.clone()).await?);
            assert!(!activate(tx, SESSION, PROJECT, None, sink).await?);
            Ok::<_, TransactionError>(())
        })
        .await?;
        assert!(events.lock().unwrap().is_empty());
        assert_eq!(stored(&pool).await?.0, "deleted");
        Ok(())
    })
}

#[test]
fn rolled_back_activation_emits_nothing() -> Result<()> {
    with_session("expired", async |pool| {
        as_chat(&pool).await?;
        let (sink, events) = capture();
        let result = pool
            .transaction(None, async |tx| {
                assert!(activate(tx, SESSION, PROJECT, None, sink).await?);
                tx.execute("SELECT 1 / 0", &[]).await?;
                Ok::<_, TransactionError>(())
            })
            .await;
        assert!(result.is_err());
        assert!(events.lock().unwrap().is_empty());
        assert_eq!(stored(&pool).await?.0, "expired");
        Ok(())
    })
}

#[test]
fn activation_waits_for_variables_before_locking_row() -> Result<()> {
    with_fixture("expired", async |pool, url| {
        as_chat(&pool).await?;
        let (observer, connection) = tokio_postgres::connect(url, tokio_postgres::NoTls).await?;
        let connection = tokio::spawn(connection);
        let pool = Arc::new(pool);
        let worker = pool.clone();
        let (sink, events) = capture();
        let task = pool
            .transaction(None, async |tx| {
                tx.acquire_lock(&SessionVariableMutation {
                    session_id: SESSION,
                })
                .await?;
                let mut task = tokio::spawn(async move {
                    worker
                        .transaction(None, async |tx| {
                            activate(tx, SESSION, PROJECT, None, sink).await
                        })
                        .await
                });
                let waited = tokio::time::timeout(LIMIT, async {
                    tokio::select! {
                        _ = &mut task => false,
                        () = wait_for_advisory_waiter(&observer) => true,
                    }
                })
                .await
                .expect("activation must reach the variables lock");
                assert!(
                    waited,
                    "activation returned before the variables key was released"
                );
                observer
                    .query_one(
                        "SELECT id FROM sessions WHERE id = $1 FOR UPDATE NOWAIT",
                        &[&SESSION],
                    )
                    .await
                    .expect("activation holds no row lock yet");
                assert!(events.lock().unwrap().is_empty());
                Ok::<_, TransactionError>(task)
            })
            .await?;
        assert!(tokio::time::timeout(LIMIT, task).await???);
        drop(observer);
        connection.await??;
        Ok(())
    })
}
