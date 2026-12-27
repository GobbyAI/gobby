use super::*;
use gobby_core::postgres_pool::Transaction;
use gobby_core::route_family::BoxFut;
use gobby_sessions::expiry::{HandoffCandidate, ReleasedTerminals};
use gobby_sessions::jobs::{DueSession, ExpirySettings, ExpiryStep, run_expiry_step};

const MARKER: &str = "_web_chat_cleared";

async fn prepare_row(pool: &Pool) -> Result<(SessionRow, bool)> {
    Ok(pool
        .transaction(None, async |tx| {
            read_for_prepare(tx, SESSION, PROJECT).await
        })
        .await?
        .expect("stored web chat"))
}

async fn clear_chat(pool: &Pool, sink: StatusSink) -> Result<bool> {
    Ok(pool
        .transaction(None, async |tx| clear(tx, SESSION, PROJECT, sink).await)
        .await?)
}

async fn activate_chat(pool: &Pool, id: Option<&str>, sink: StatusSink) -> Result<bool> {
    Ok(pool
        .transaction(None, async |tx| {
            activate(tx, SESSION, PROJECT, id, sink).await
        })
        .await?)
}

#[test]
fn clear_keeps_identity_and_activation_consumes_only_the_matching_marker() -> Result<()> {
    with_session("active", async |pool| {
        as_chat(&pool).await?;
        let (sink, events) = capture();
        let (before, marker) = prepare_row(&pool).await?;
        assert!(!marker);
        pool.transaction(None, async |tx| approve(tx, SESSION, PROJECT, KEY).await)
            .await?;

        assert!(clear_chat(&pool, sink.clone()).await?);
        let (cleared, marker) = prepare_row(&pool).await?;
        assert!(marker);
        assert_eq!(cleared.external_id, before.external_id);
        let (status, approvals) = stored(&pool).await?;
        assert_eq!(status, "completed");
        assert!(approvals.is_none_or(|value| value == json!([])));
        let changes = events.lock().unwrap().len();
        assert!(clear_chat(&pool, sink.clone()).await?);
        assert_eq!(events.lock().unwrap().len(), changes);

        // A late event can set the status active after Clear.
        pool.transaction(None, async |tx| {
            tx.execute(
                "UPDATE sessions SET status = 'active' WHERE id = $1",
                &[&SESSION],
            )
            .await
        })
        .await?;
        for refused in [None, Some("a-different-provider-id")] {
            assert!(!activate_chat(&pool, refused, sink.clone()).await?);
            let (row, marker) = prepare_row(&pool).await?;
            assert!(marker);
            assert_eq!(row.external_id, cleared.external_id);
            assert_eq!(events.lock().unwrap().len(), changes);
        }

        let old_id = Some(cleared.external_id.as_str());
        assert!(activate_chat(&pool, old_id, sink.clone()).await?);
        let (rotated, marker) = prepare_row(&pool).await?;
        assert!(!marker);
        assert_ne!(rotated.external_id, cleared.external_id);
        assert!(rotated.external_id.starts_with("web-chat-bootstrap:"));
        assert_eq!(rotated.status.as_deref(), Some("active"));
        let changes = events.lock().unwrap().len();
        assert!(!activate_chat(&pool, old_id, sink.clone()).await?);
        let (unchanged, marker) = prepare_row(&pool).await?;
        assert!(!marker);
        assert_eq!(unchanged.external_id, rotated.external_id);
        assert_eq!(unchanged.status, rotated.status);
        assert_eq!(events.lock().unwrap().len(), changes);

        assert!(clear_chat(&pool, sink.clone()).await?);
        assert!(!activate_chat(&pool, old_id, sink).await?);
        let (second_clear, marker) = prepare_row(&pool).await?;
        assert!(marker);
        assert_eq!(second_clear.external_id, rotated.external_id);
        assert_eq!(second_clear.status.as_deref(), Some("completed"));
        Ok(())
    })
}

#[test]
fn late_active_status_cannot_restore_approvals_after_clear() -> Result<()> {
    with_session("active", async |pool| {
        as_chat(&pool).await?;
        let (sink, _) = capture();
        assert!(clear_chat(&pool, sink.clone()).await?);
        let (cleared, marker) = prepare_row(&pool).await?;
        assert!(marker);
        pool.transaction(None, async |tx| {
            tx.execute(
                "UPDATE sessions SET status = 'active' WHERE id = $1",
                &[&SESSION],
            )
            .await
        })
        .await?;
        let approved = pool
            .transaction(None, async |tx| approve(tx, SESSION, PROJECT, KEY).await)
            .await?;
        pool.transaction(None, async |tx| {
            tx.execute(
                "UPDATE sessions SET approved_tools_json = $2 WHERE id = $1",
                &[&SESSION, &json!([KEY])],
            )
            .await
        })
        .await?;

        assert!(activate_chat(&pool, Some(&cleared.external_id), sink).await?);
        let (_, after_activation) = stored(&pool).await?;
        assert!(after_activation.is_none_or(|value| value == json!([])));
        assert!(!approved);
        Ok(())
    })
}

#[test]
fn clear_refuses_an_ineligible_row_and_rolls_back_a_failed_write() -> Result<()> {
    with_fixture("active", async |pool, url| {
        let (sink, events) = capture();
        assert!(!clear_chat(&pool, sink.clone()).await?);
        as_chat(&pool).await?;
        let (before, _) = prepare_row(&pool).await?;
        let other = Uuid::new_v4();
        for (session, project) in [(SESSION, other), (other, PROJECT)] {
            let cleared = pool
                .transaction(None, async |tx| {
                    clear(tx, session, project, sink.clone()).await
                })
                .await?;
            assert!(!cleared);
        }

        let (owner, connection) = tokio_postgres::connect(url, tokio_postgres::NoTls).await?;
        let connection = tokio::spawn(connection);
        owner
            .batch_execute(
                "ALTER TABLE sessions ADD CONSTRAINT fixture_clear_write_failure
                 CHECK (status <> 'completed')",
            )
            .await?;
        let clear_result = clear_chat(&pool, sink).await;
        owner
            .batch_execute("ALTER TABLE sessions DROP CONSTRAINT fixture_clear_write_failure")
            .await?;
        drop(owner);
        connection.await??;

        assert!(clear_result.is_err());
        let (after, marker) = prepare_row(&pool).await?;
        assert!(!marker);
        assert_eq!(after.status, before.status);
        assert_eq!(after.external_id, before.external_id);
        assert!(events.lock().unwrap().is_empty());
        Ok(())
    })
}

#[test]
fn clear_preserves_a_deleted_row_and_rotates_a_marked_empty_external_id() -> Result<()> {
    with_session("deleted", async |pool| {
        as_chat(&pool).await?;
        let (sink, events) = capture();
        assert!(!clear_chat(&pool, sink.clone()).await?);
        let (deleted, marker) = prepare_row(&pool).await?;
        assert!(!marker);
        assert_eq!(deleted.status.as_deref(), Some("deleted"));
        assert!(events.lock().unwrap().is_empty());

        pool.transaction(None, async |tx| {
            tx.execute(
                "UPDATE sessions SET status = 'active', external_id = '' WHERE id = $1",
                &[&SESSION],
            )
            .await
        })
        .await?;
        assert!(clear_chat(&pool, sink.clone()).await?);
        let (cleared, marker) = prepare_row(&pool).await?;
        assert!(marker);
        assert!(cleared.external_id.is_empty());
        assert!(!activate_chat(&pool, None, sink.clone()).await?);
        assert!(activate_chat(&pool, Some(""), sink).await?);
        let (active, marker) = prepare_row(&pool).await?;
        assert!(!marker);
        assert!(active.external_id.starts_with("web-chat-bootstrap:"));
        Ok(())
    })
}

struct NoTerminals;

impl ReleasedTerminals for NoTerminals {
    fn released_handoff_sessions<'a>(
        &'a self,
        _: &'a Transaction<'_>,
        _: &'a [HandoffCandidate],
    ) -> BoxFut<'a, Result<Vec<Uuid>, TransactionError>> {
        Box::pin(async { Ok(Vec::new()) })
    }
}

async fn expiry_step(pool: &Pool, step: ExpiryStep, sink: &StatusSink) -> Result<u64> {
    let settings = ExpirySettings {
        idle_minutes: 10.0,
        stale_hours: 1.0,
        machine_id: None,
    };
    let ids = [SESSION];
    let due = step.expires_sessions().then_some(DueSession {
        id: SESSION,
        selected: &ids,
    });
    Ok(pool
        .transaction(None, async |tx| {
            run_expiry_step(tx, step, due, &settings, &NoTerminals, sink).await
        })
        .await?)
}

async fn age_expired_row(pool: &Pool) -> Result<()> {
    pool.transaction(None, async |tx| {
        tx.execute(
            "UPDATE sessions SET updated_at = NOW() - INTERVAL '25 hours' WHERE id = $1",
            &[&SESSION],
        )
        .await
    })
    .await?;
    Ok(())
}

async fn expire_chat(pool: &Pool, sink: &StatusSink) -> Result<()> {
    pool.transaction(None, async |tx| {
        tx.execute(
            "UPDATE sessions SET status = 'active', last_activity = NOW() - INTERVAL '2 hours'
             WHERE id = $1",
            &[&SESSION],
        )
        .await
    })
    .await?;
    assert_eq!(expiry_step(pool, ExpiryStep::StaleSessions, sink).await?, 1);
    age_expired_row(pool).await
}

#[test]
fn expiry_keeps_cleared_chat_variables_until_fresh_activation() -> Result<()> {
    with_session("active", async |pool| {
        as_chat(&pool).await?;
        let (sink, _) = capture();
        assert!(clear_chat(&pool, sink.clone()).await?);
        expire_chat(&pool, &sink).await?;

        assert_eq!(
            expiry_step(&pool, ExpiryStep::ExpiredVariables, &sink).await?,
            0
        );
        let (expired, marker) = prepare_row(&pool).await?;
        assert!(marker);
        assert_eq!(expired.status.as_deref(), Some("expired"));
        assert!(activate_chat(&pool, Some(&expired.external_id), sink.clone()).await?);
        let (active, marker) = prepare_row(&pool).await?;
        assert!(!marker);
        assert_ne!(active.external_id, expired.external_id);
        assert!(active.external_id.starts_with("web-chat-bootstrap:"));

        // Keep a row to purge after the marker is gone, regardless of whether
        // marker consumption itself removes an otherwise empty variables row.
        seed_variables(&pool, json!({"fixture": true})).await?;
        expire_chat(&pool, &sink).await?;
        assert_eq!(
            expiry_step(&pool, ExpiryStep::ExpiredVariables, &sink).await?,
            1
        );
        Ok(())
    })
}

async fn seed_variables(pool: &Pool, variables: Value) -> Result<()> {
    pool.transaction(None, async |tx| {
        tx.execute(
            "INSERT INTO session_variables (session_id, variables) VALUES ($1, $2)
             ON CONFLICT (session_id) DO UPDATE SET variables = EXCLUDED.variables",
            &[&SESSION, &variables],
        )
        .await
    })
    .await?;
    Ok(())
}

#[test]
fn expiry_still_removes_marked_deleted_and_unmarked_expired_chat_variables() -> Result<()> {
    for (status, variables) in [
        ("deleted", json!({(MARKER): true})),
        ("expired", json!({"fixture": true})),
    ] {
        with_session(status, async |pool| {
            as_chat(&pool).await?;
            seed_variables(&pool, variables).await?;
            age_expired_row(&pool).await?;
            let (sink, _) = capture();
            assert_eq!(
                expiry_step(&pool, ExpiryStep::ExpiredVariables, &sink).await?,
                1
            );
            Ok(())
        })?;
    }
    Ok(())
}
