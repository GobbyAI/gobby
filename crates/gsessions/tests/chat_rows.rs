//! Pair A. Exercise the row locks and the real transaction's post-commit callbacks.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_core::session_variables::SessionVariableMutation;
use gobby_sessions::chat_rows::{activate, approve, read};
use gobby_sessions::events::StatusEffects;
use gobby_sessions::mutate::{StatusSink, status_effect_sink};
use serde_json::{Value, json};
use uuid::Uuid;

mod support;
use support::{PROJECT, SESSION, with_fixture, with_session};

const LIMIT: Duration = Duration::from_secs(10);
const KEY: &str = "Read";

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
            pool.transaction(None, async |tx| {
                assert!(!approve(tx, SESSION, other, KEY).await?);
                assert!(!approve(tx, other, PROJECT, KEY).await?);
                if status != "active" {
                    assert!(!approve(tx, SESSION, PROJECT, KEY).await?);
                }
                Ok::<_, TransactionError>(())
            })
            .await?;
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
                assert!(activate(tx, SESSION, PROJECT, sink.clone()).await?);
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
                assert!(activate(tx, SESSION, PROJECT, sink).await?);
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
            assert!(!activate(tx, SESSION, PROJECT, sink.clone()).await?);
            Ok::<_, TransactionError>(())
        })
        .await?;
        as_chat(&pool).await?;
        pool.transaction(None, async |tx| {
            assert!(!activate(tx, SESSION, Uuid::new_v4(), sink.clone()).await?);
            assert!(!activate(tx, SESSION, PROJECT, sink).await?);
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
                assert!(activate(tx, SESSION, PROJECT, sink).await?);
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
                        .transaction(None, async |tx| activate(tx, SESSION, PROJECT, sink).await)
                        .await
                });
                let waiting =
                    async {
                        let mut tick = tokio::time::interval(Duration::from_millis(20));
                        loop {
                            tick.tick().await;
                            let row = observer.query_one(
                            "SELECT EXISTS(SELECT 1 FROM pg_locks l JOIN pg_stat_activity a \
                             ON a.pid = l.pid WHERE a.datname = current_database() \
                             AND l.locktype = 'advisory' AND NOT l.granted)",
                            &[],
                        ).await.unwrap();
                            if row.get::<_, bool>(0) {
                                break;
                            }
                        }
                    };
                let waited = tokio::time::timeout(LIMIT, async {
                    tokio::select! {
                        _ = &mut task => false,
                        () = waiting => true,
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
