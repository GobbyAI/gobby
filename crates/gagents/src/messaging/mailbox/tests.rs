use std::sync::Arc;

use anyhow::Result;
use chrono::{TimeDelta, Utc};
use gobby_core::postgres_pool::TransactionError;
use serde_json::json;
use uuid::Uuid;

use super::{
    BackFence, HandoffContinuationTarget, Mailbox, Message, delete_delivered_before_in,
    expire_zombies_in, get_in, has_pending_in, insert_in, latest_from_sender_in, pending_count_in,
    pending_in, pending_wakes_in, wake_recipients_in,
};
use crate::messaging::mailbox_support::{Fixture, RecordingWake};

#[tokio::test]
async fn committed_message_is_durable_before_any_wake() -> Result<()> {
    let fixture = Fixture::open().await?;
    let message = fixture.message().await?;
    fixture
        .pool
        .transaction(None, async |tx| insert_in(tx, &message).await)
        .await?;

    // Independent connection observes persistence before any wake is attempted.
    let raw = fixture
        .client
        .query_opt(
            "SELECT from_session, to_session, content, priority, sent_at,
                    message_type, metadata_json, delivered_at
             FROM inter_session_messages WHERE id = $1",
            &[&message.id],
        )
        .await?;
    assert!(
        raw.is_some(),
        "a committed send must persist before wake dispatch"
    );
    let raw = raw.unwrap();
    assert_eq!(raw.get::<_, Uuid>(0), message.from_session);
    assert_eq!(raw.get::<_, Uuid>(1), message.to_session);
    assert_eq!(raw.get::<_, String>(2), message.content);
    assert_eq!(raw.get::<_, String>(3), message.priority);
    assert_eq!(raw.get::<_, chrono::DateTime<Utc>>(4), message.sent_at);
    assert_eq!(raw.get::<_, String>(5), message.message_type);
    assert_eq!(raw.get::<_, Option<serde_json::Value>>(6), message.metadata);
    assert_eq!(raw.get::<_, Option<chrono::DateTime<Utc>>>(7), None);
    let stored = fixture
        .pool
        .transaction(None, async |tx| get_in(tx, message.id).await)
        .await?;
    assert_eq!(stored, Some(message));
    Ok(())
}

#[tokio::test]
async fn aborted_message_transaction_leaves_no_row() -> Result<()> {
    let fixture = Fixture::open().await?;
    let message = fixture.message().await?;
    let outcome: Result<(), TransactionError> = fixture
        .pool
        .transaction(None, async |tx| {
            insert_in(tx, &message).await?;
            assert_eq!(get_in(tx, message.id).await?, Some(message.clone()));
            Err(TransactionError::Aborted)
        })
        .await;
    assert!(matches!(outcome, Err(TransactionError::Aborted)));
    let raw = fixture
        .client
        .query_opt(
            "SELECT id FROM inter_session_messages WHERE id = $1",
            &[&message.id],
        )
        .await?;
    assert!(
        raw.is_none(),
        "an aborted send must leave no queued message"
    );
    Ok(())
}

#[tokio::test]
async fn pending_mailbox_and_wake_queries_preserve_order_and_filtering() -> Result<()> {
    let fixture = Fixture::open().await?;
    let mut base = fixture.message().await?;
    base.id = Uuid::from_u128(1);
    let first = base.clone();
    let second = Message {
        id: Uuid::from_u128(2),
        metadata: Some(json!({"wake_requested": false})),
        ..base.clone()
    };
    let third = Message {
        id: Uuid::from_u128(3),
        sent_at: base.sent_at + TimeDelta::seconds(1),
        ..base.clone()
    };
    let delivered = Message {
        id: Uuid::from_u128(4),
        sent_at: base.sent_at + TimeDelta::seconds(2),
        delivered_at: Some(base.sent_at + TimeDelta::seconds(3)),
        ..base.clone()
    };
    let no_wake = Message {
        id: Uuid::from_u128(5),
        sent_at: base.sent_at - TimeDelta::seconds(1),
        metadata: None,
        ..base.clone()
    };
    let other = Message {
        id: Uuid::from_u128(6),
        from_session: base.to_session,
        to_session: base.from_session,
        sent_at: base.sent_at - TimeDelta::seconds(2),
        ..base.clone()
    };
    fixture
        .pool
        .transaction(None, async |tx| {
            // Deliberately insert in an arbitrary order; the SQL controls the result order.
            for message in [&third, &second, &delivered, &other, &first, &no_wake] {
                insert_in(tx, message).await?;
            }
            assert_eq!(
                pending_in(tx, base.to_session).await?,
                vec![
                    no_wake.clone(),
                    first.clone(),
                    second.clone(),
                    third.clone()
                ]
            );
            assert_eq!(pending_count_in(tx, base.to_session).await?, 4);
            assert!(has_pending_in(tx, base.to_session).await?);
            assert_eq!(
                pending_wakes_in(tx, base.to_session).await?,
                vec![first.clone(), third.clone()]
            );
            assert_eq!(
                wake_recipients_in(tx).await?,
                vec![base.from_session, base.to_session]
            );
            assert_eq!(
                latest_from_sender_in(tx, base.from_session).await?,
                Some(delivered)
            );
            let unknown = Uuid::new_v4();
            assert_eq!(pending_count_in(tx, unknown).await?, 0);
            assert!(!has_pending_in(tx, unknown).await?);
            assert!(pending_in(tx, unknown).await?.is_empty());
            Ok::<_, TransactionError>(())
        })
        .await?;
    Ok(())
}

#[tokio::test]
async fn mailbox_retention_is_bounded_ordered_and_keeps_unread_rows() -> Result<()> {
    let fixture = Fixture::open().await?;
    let base = fixture.message().await?;
    let cutoff = base.sent_at + TimeDelta::seconds(10);
    let old = cutoff - TimeDelta::seconds(1);
    let mut rows = Vec::new();
    for (id, delivered_at) in [
        (4, Some(old)),
        (2, Some(old)),
        (1, Some(old - TimeDelta::seconds(1))),
        (3, Some(cutoff)),
        (5, None),
    ] {
        rows.push(Message {
            id: Uuid::from_u128(id),
            delivered_at,
            ..base.clone()
        });
    }
    fixture
        .pool
        .transaction(None, async |tx| {
            for row in &rows {
                insert_in(tx, row).await?;
            }
            assert_eq!(delete_delivered_before_in(tx, cutoff, 2).await?, 2);
            for id in [1, 2] {
                assert!(get_in(tx, Uuid::from_u128(id)).await?.is_none());
            }
            for id in [3, 4, 5] {
                assert!(get_in(tx, Uuid::from_u128(id)).await?.is_some());
            }
            assert_eq!(delete_delivered_before_in(tx, cutoff, 2).await?, 1);
            assert_eq!(delete_delivered_before_in(tx, cutoff, 2).await?, 0);
            assert_eq!(pending_count_in(tx, base.to_session).await?, 1);
            Ok::<_, TransactionError>(())
        })
        .await?;
    Ok(())
}

#[tokio::test]
async fn zombie_cleanup_marks_only_stale_closed_or_expired_recipients() -> Result<()> {
    let fixture = Fixture::open().await?;
    let base = fixture.message().await?;
    let now = base.sent_at + TimeDelta::hours(72);
    let cutoff = now - TimeDelta::hours(48);
    let old = cutoff - TimeDelta::seconds(1);
    let fresh = Message {
        id: Uuid::new_v4(),
        from_session: base.to_session,
        to_session: base.from_session,
        ..base.clone()
    };
    fixture
        .client
        .execute(
            "UPDATE sessions SET status = 'closed', updated_at = $2 WHERE id = $1",
            &[&base.to_session, &old],
        )
        .await?;
    fixture
        .client
        .execute(
            "UPDATE sessions SET status = 'expired', updated_at = $2 WHERE id = $1",
            &[&base.from_session, &cutoff],
        )
        .await?;
    fixture
        .pool
        .transaction(None, async |tx| {
            insert_in(tx, &base).await?;
            insert_in(tx, &fresh).await?;
            assert_eq!(expire_zombies_in(tx, now, cutoff).await?, 1);
            assert_eq!(get_in(tx, base.id).await?.unwrap().delivered_at, Some(now));
            assert_eq!(get_in(tx, fresh.id).await?.unwrap().delivered_at, None);
            assert_eq!(expire_zombies_in(tx, now, cutoff).await?, 0);
            Ok::<_, TransactionError>(())
        })
        .await?;
    Ok(())
}

#[tokio::test]
async fn mailbox_dispatch_observes_complete_commit_and_only_owed_wakes() -> Result<()> {
    let fixture = Fixture::open().await?;
    let first = fixture.message().await?;
    let second = Message {
        id: Uuid::new_v4(),
        metadata: Some(json!({"wake_requested": false})),
        ..first.clone()
    };
    let pool = Arc::new(fixture.pool);
    let wake = RecordingWake::new(pool.clone(), vec![first.id, second.id], false);
    let mailbox = Mailbox::new(pool, wake.clone());
    let outcomes = mailbox
        .persist_and_dispatch(&[first.clone(), second.clone()])
        .await?;
    assert_eq!(*wake.seen.lock().unwrap(), vec![first.id]);
    assert_eq!(outcomes.len(), 1);
    assert_eq!(outcomes[0].message_id, first.id);
    assert_eq!(outcomes[0].session_id, first.to_session);
    assert!(outcomes[0].delivered);
    assert_eq!(mailbox.get(second.id).await?, Some(second));
    Ok(())
}

#[tokio::test]
async fn mailbox_dispatch_is_never_called_after_failed_commit() -> Result<()> {
    let fixture = Fixture::open().await?;
    let message = fixture.message().await?;
    let pool = Arc::new(fixture.pool);
    let wake = RecordingWake::new(pool.clone(), vec![message.id], false);
    let mailbox = Mailbox::new(pool, wake.clone());
    // The second row violates the primary key; the first must roll back.
    let outcome = mailbox
        .persist_and_dispatch(&[message.clone(), message.clone()])
        .await;
    assert!(outcome.is_err());
    assert!(wake.seen.lock().unwrap().is_empty());
    assert!(mailbox.get(message.id).await?.is_none());
    Ok(())
}

#[tokio::test]
async fn mailbox_wake_failure_is_correlated_without_losing_committed_row() -> Result<()> {
    let fixture = Fixture::open().await?;
    let message = fixture.message().await?;
    let pool = Arc::new(fixture.pool);
    let wake = RecordingWake::new(pool.clone(), vec![message.id], true);
    let mailbox = Mailbox::new(pool, wake.clone());
    let outcomes = mailbox
        .persist_and_dispatch(std::slice::from_ref(&message))
        .await?;
    assert_eq!(*wake.seen.lock().unwrap(), vec![message.id]);
    assert_eq!(outcomes.len(), 1);
    assert_eq!(outcomes[0].message_id, message.id);
    assert_eq!(outcomes[0].session_id, message.to_session);
    assert!(!outcomes[0].delivered);
    assert_eq!(
        outcomes[0].details,
        json!({"error_code": "wake_dispatch_failed"})
    );
    assert_eq!(mailbox.get(message.id).await?, Some(message));
    Ok(())
}

#[tokio::test]
async fn mailbox_dispatch_uses_only_canonical_committed_undelivered_wake_rows() -> Result<()> {
    let fixture = Fixture::open().await?;
    let committed = fixture.message().await?;
    let uncommitted = Message {
        id: Uuid::new_v4(),
        ..committed.clone()
    };
    let queued = Message {
        id: Uuid::new_v4(),
        metadata: Some(json!({"wake_requested": false})),
        ..committed.clone()
    };
    let delivered = Message {
        id: Uuid::new_v4(),
        delivered_at: Some(committed.sent_at + TimeDelta::seconds(1)),
        ..committed.clone()
    };
    fixture
        .pool
        .transaction(None, async |tx| {
            for message in [&committed, &queued, &delivered] {
                insert_in(tx, message).await?;
            }
            Ok::<_, TransactionError>(())
        })
        .await?;
    let pool = Arc::new(fixture.pool);
    let wake = RecordingWake::new(pool.clone(), vec![committed.id], false);
    let mailbox = Mailbox::new(pool, wake.clone());
    let stale_input = Message {
        to_session: committed.from_session,
        ..committed.clone()
    };
    let outcomes = mailbox
        .dispatch_mailbox_wakes(&[uncommitted, queued, delivered, stale_input])
        .await?;
    assert_eq!(*wake.seen.lock().unwrap(), vec![committed.id]);
    assert_eq!(outcomes.len(), 1);
    assert_eq!(outcomes[0].message_id, committed.id);
    assert_eq!(outcomes[0].session_id, committed.to_session);
    assert!(outcomes[0].delivered);
    Ok(())
}

#[tokio::test]
async fn mailbox_service_replay_reads_only_pending_wakes_in_order() -> Result<()> {
    let fixture = Fixture::open().await?;
    let mut base = fixture.message().await?;
    base.id = Uuid::from_u128(1);
    let second = Message {
        id: Uuid::from_u128(2),
        ..base.clone()
    };
    let other = Message {
        id: Uuid::from_u128(3),
        from_session: base.to_session,
        to_session: base.from_session,
        sent_at: base.sent_at - TimeDelta::seconds(1),
        ..base.clone()
    };
    let queued = Message {
        id: Uuid::from_u128(4),
        metadata: Some(json!({"wake_requested": false})),
        ..base.clone()
    };
    let delivered = Message {
        id: Uuid::from_u128(5),
        delivered_at: Some(base.sent_at),
        ..base.clone()
    };
    fixture
        .pool
        .transaction(None, async |tx| {
            for row in [&second, &queued, &other, &delivered, &base] {
                insert_in(tx, row).await?;
            }
            Ok::<_, TransactionError>(())
        })
        .await?;
    let pool = Arc::new(fixture.pool);
    let wake = RecordingWake::new(pool.clone(), vec![base.id, second.id], false);
    let mailbox = Mailbox::new(pool, wake.clone());
    assert_eq!(
        mailbox.wake_recipients().await?,
        vec![base.from_session, base.to_session]
    );
    let owed = mailbox.pending_wakes(base.to_session).await?;
    assert_eq!(owed, vec![base.clone(), second.clone()]);
    assert!(mailbox.pending_wakes(Uuid::new_v4()).await?.is_empty());
    assert_eq!(mailbox.dispatch_mailbox_wakes(&owed).await?.len(), 2);
    assert_eq!(*wake.seen.lock().unwrap(), vec![base.id, second.id]);
    Ok(())
}

#[tokio::test]
async fn mailbox_service_retention_is_bounded_and_committed() -> Result<()> {
    let fixture = Fixture::open().await?;
    let base = fixture.message().await?;
    // Clock fixture: Python derives its cutoff from the database clock. Native
    // maintenance accepts the scheduler's explicit cutoff (ruling d7d354bc).
    let cutoff = base.sent_at + TimeDelta::seconds(10);
    let old = cutoff - TimeDelta::seconds(1);
    let mut rows = Vec::new();
    for (id, delivered_at) in [(2, Some(old)), (1, Some(old)), (3, Some(cutoff)), (4, None)] {
        rows.push(Message {
            id: Uuid::from_u128(id),
            delivered_at,
            ..base.clone()
        });
    }
    fixture
        .pool
        .transaction(None, async |tx| {
            for row in &rows {
                insert_in(tx, row).await?;
            }
            Ok::<_, TransactionError>(())
        })
        .await?;
    let pool = Arc::new(fixture.pool);
    let wake = RecordingWake::new(pool.clone(), vec![], false);
    let mailbox = Mailbox::new(pool, wake.clone());
    assert!(
        mailbox
            .delete_delivered_before(cutoff, u64::MAX)
            .await
            .is_err()
    );
    assert_eq!(mailbox.delete_delivered_before(cutoff, 0).await?, 0);
    assert_eq!(mailbox.delete_delivered_before(cutoff, 1).await?, 1);
    assert!(mailbox.get(Uuid::from_u128(1)).await?.is_none());
    for id in [2, 3, 4] {
        assert!(mailbox.get(Uuid::from_u128(id)).await?.is_some());
    }
    assert_eq!(mailbox.delete_delivered_before(cutoff, 2).await?, 1);
    assert_eq!(mailbox.delete_delivered_before(cutoff, 2).await?, 0);
    assert_eq!(mailbox.pending_count(base.to_session).await?, 1);
    assert!(wake.seen.lock().unwrap().is_empty());
    Ok(())
}

#[tokio::test]
async fn mailbox_service_zombie_cleanup_is_committed_and_idempotent() -> Result<()> {
    let fixture = Fixture::open().await?;
    let base = fixture.message().await?;
    // Likewise, Python uses CURRENT_TIMESTAMP / NOW() - ttl; native maintenance
    // accepts the caller's now and cutoff. Scripted timestamps pin the boundary.
    let now = base.sent_at + TimeDelta::hours(72);
    let cutoff = now - TimeDelta::hours(48);
    let old = cutoff - TimeDelta::seconds(1);
    fixture
        .client
        .execute(
            "UPDATE sessions SET status = 'closed', updated_at = $2 WHERE id = $1",
            &[&base.to_session, &old],
        )
        .await?;
    fixture
        .pool
        .transaction(None, async |tx| insert_in(tx, &base).await)
        .await?;
    let pool = Arc::new(fixture.pool);
    let wake = RecordingWake::new(pool.clone(), vec![], false);
    let mailbox = Mailbox::new(pool, wake.clone());
    assert_eq!(mailbox.expire_zombies(now, cutoff).await?, 1);
    assert_eq!(mailbox.get(base.id).await?.unwrap().delivered_at, Some(now));
    assert_eq!(mailbox.expire_zombies(now, cutoff).await?, 0);
    assert!(mailbox.pending_wakes(base.to_session).await?.is_empty());
    assert!(wake.seen.lock().unwrap().is_empty());
    Ok(())
}

#[tokio::test]
async fn handoff_continuation_writes_queued_self_message_with_attempt_metadata() -> Result<()> {
    let fixture = Fixture::open().await?;
    let base = fixture.message().await?;
    let session_id = base.to_session;
    let scope = fixture.client.query_one(
        "UPDATE sessions SET session_type = 'terminal', status = 'awaiting_handoff' WHERE id = $1
         RETURNING machine_id, project_id, external_id",
        &[&session_id],
    ).await?;
    let pool = Arc::new(fixture.pool);
    let wake = RecordingWake::new(pool.clone(), vec![], false);
    let mailbox = Mailbox::new(pool, wake.clone());
    let target = HandoffContinuationTarget {
        session_id,
        machine_id: scope.get(0),
        project_id: scope.get(1),
        source: "codex",
        external_id: scope.get(2),
    };
    for attempt_id in [Some("synthetic-attempt"), None] {
        let id = mailbox
            .write_handoff_continuation(target, "synthetic continuation", attempt_id)
            .await?
            .expect("settled target admits a continuation");
        let row = mailbox.get(id).await?;
        assert!(row.is_some(), "continuation row must commit before return");
        let row = row.unwrap();
        assert_eq!(row.from_session, session_id);
        assert_eq!(row.to_session, session_id);
        assert_eq!(row.content, "synthetic continuation");
        assert_eq!(row.message_type, "handoff_continuation");
        assert_eq!(row.priority, "normal");
        assert_eq!(row.delivered_at, None);
        assert_eq!(
            row.metadata,
            Some(json!({"attempt_id": attempt_id, "compact_continuation": true}))
        );
    }
    assert_eq!(mailbox.pending_count(session_id).await?, 2);
    assert!(mailbox.pending_wakes(session_id).await?.is_empty());
    assert!(wake.seen.lock().unwrap().is_empty());
    Ok(())
}

#[tokio::test]
async fn handoff_continuation_refuses_a_target_outside_the_settled_scope() -> Result<()> {
    let fixture = Fixture::open().await?;
    let session_id = fixture.message().await?.to_session;
    let scope = fixture
        .client
        .query_one(
            "UPDATE sessions SET session_type = 'terminal' WHERE id = $1
         RETURNING machine_id, project_id, external_id",
            &[&session_id],
        )
        .await?;
    let target = HandoffContinuationTarget {
        session_id,
        machine_id: scope.get(0),
        project_id: scope.get(1),
        source: "codex",
        external_id: scope.get(2),
    };
    let pool = Arc::new(fixture.pool);
    let wake = RecordingWake::new(pool.clone(), vec![], false);
    let mailbox = Mailbox::new(pool, wake.clone());
    for mismatched in [
        HandoffContinuationTarget {
            machine_id: Uuid::new_v4(),
            ..target
        },
        HandoffContinuationTarget {
            project_id: Uuid::new_v4(),
            ..target
        },
        HandoffContinuationTarget {
            source: "claude",
            ..target
        },
        HandoffContinuationTarget {
            external_id: "replaced external id",
            ..target
        },
    ] {
        let message = mailbox
            .write_handoff_continuation(mismatched, "scoped continuation", Some("fixture"))
            .await?;
        assert_eq!(message, None);
    }
    for status in ["expired", "deleted"] {
        fixture
            .client
            .execute(
                "UPDATE sessions SET status = $2 WHERE id = $1",
                &[&session_id, &status],
            )
            .await?;
        assert_eq!(
            mailbox
                .write_handoff_continuation(target, "closed continuation", None)
                .await?,
            None
        );
    }
    assert_eq!(mailbox.pending_count(session_id).await?, 0);
    assert!(wake.seen.lock().unwrap().is_empty());
    Ok(())
}

#[tokio::test]
async fn command_result_writes_queued_self_message_without_live_wake() -> Result<()> {
    let fixture = Fixture::open().await?;
    let base = fixture.message().await?;
    let session_id = base.to_session;
    let pool = Arc::new(fixture.pool);
    let wake = RecordingWake::new(pool.clone(), vec![], false);
    let mailbox = Mailbox::new(pool, wake.clone());
    let id = mailbox
        .write_command_result(session_id, "synthetic result", serde_json::Value::Null)
        .await?;
    let row = mailbox.get(id).await?;
    assert!(row.is_some(), "command result must commit before return");
    let row = row.unwrap();
    assert_eq!(row.from_session, session_id);
    assert_eq!(row.to_session, session_id);
    assert_eq!(row.content, "synthetic result");
    assert_eq!(row.message_type, "command_result");
    assert_eq!(row.priority, "normal");
    assert_eq!(row.metadata, None);
    assert_eq!(row.delivered_at, None);
    let metadata = json!({"fixture": "context"});
    let second = mailbox
        .write_command_result(session_id, "other result", metadata.clone())
        .await?;
    assert_ne!(id, second);
    assert_eq!(mailbox.get(second).await?.unwrap().metadata, Some(metadata));
    assert_eq!(mailbox.pending_count(session_id).await?, 2);
    assert!(mailbox.pending_wakes(session_id).await?.is_empty());
    assert!(wake.seen.lock().unwrap().is_empty());
    Ok(())
}

#[tokio::test]
async fn command_result_refuses_reserved_wake_metadata_without_writing() -> Result<()> {
    let fixture = Fixture::open().await?;
    let base = fixture.message().await?;
    let session_id = base.to_session;
    let pool = Arc::new(fixture.pool);
    let wake = RecordingWake::new(pool.clone(), vec![], false);
    let mailbox = Mailbox::new(pool, wake.clone());
    for reserved in [json!(true), json!(false), serde_json::Value::Null] {
        let result = mailbox
            .write_command_result(
                session_id,
                "synthetic rejected result",
                json!({"wake_requested": reserved}),
            )
            .await;
        assert!(result.is_err(), "reserved wake metadata must be refused");
        assert_eq!(
            result.unwrap_err().class(),
            gobby_core::domain_error::DomainErrorClass::Validation
        );
    }
    assert_eq!(mailbox.pending_count(session_id).await?, 0);
    assert!(wake.seen.lock().unwrap().is_empty());
    Ok(())
}

#[tokio::test]
async fn agent_recovery_deduplicates_by_python_canonical_uuid() -> Result<()> {
    let fixture = Fixture::open().await?;
    let base = fixture.message().await?;
    let pool = Arc::new(fixture.pool);
    let wake = RecordingWake::new(pool.clone(), vec![], false);
    let mailbox = Mailbox::new(pool, wake.clone());
    let run_id = Uuid::new_v4();
    let key = r#"boot "β" 🌍"#;
    let payload = format!(
        r#"{{"child_session_id": "{}", "dedupe_key": "boot \"\u03b2\" \ud83c\udf0d", "event": "reconnected", "run_id": "{}"}}"#,
        base.from_session, run_id
    );
    let expected_id = Uuid::new_v5(
        &Uuid::NAMESPACE_URL,
        format!("gobby:agent-recovery:{}:{payload}", base.to_session).as_bytes(),
    );
    let notice = |content| super::AgentRecoveryNotice {
        child_session_id: base.from_session,
        parent_session_id: base.to_session,
        run_id,
        content,
        event: "reconnected",
        dedupe_key: Some(key),
    };
    assert!(
        mailbox
            .write_agent_recovery(notice("first recovery"))
            .await?
    );
    assert!(
        !mailbox
            .write_agent_recovery(notice("repeat recovery"))
            .await?
    );
    let row = mailbox.get(expected_id).await?.unwrap();
    assert_eq!(row.from_session, base.from_session);
    assert_eq!(row.to_session, base.to_session);
    assert_eq!(row.content, "first recovery");
    assert_eq!(row.priority, "normal");
    assert_eq!(row.message_type, "agent_recovery");
    assert_eq!(row.delivered_at, None);
    assert_eq!(row.metadata, Some(serde_json::from_str(&payload)?));
    assert_eq!(mailbox.pending_count(base.to_session).await?, 1);
    assert!(mailbox.pending_wakes(base.to_session).await?.is_empty());
    assert!(wake.seen.lock().unwrap().is_empty());
    Ok(())
}

#[tokio::test]
async fn agent_recovery_without_key_writes_one_queued_row_per_call() -> Result<()> {
    let fixture = Fixture::open().await?;
    let base = fixture.message().await?;
    let pool = Arc::new(fixture.pool);
    let wake = RecordingWake::new(pool.clone(), vec![], false);
    let mailbox = Mailbox::new(pool, wake.clone());
    let run_id = Uuid::new_v4();
    for _ in 0..2 {
        assert!(
            mailbox
                .write_agent_recovery(super::AgentRecoveryNotice {
                    child_session_id: base.from_session,
                    parent_session_id: base.to_session,
                    run_id,
                    content: "synthetic relaunched notice",
                    event: "relaunched",
                    dedupe_key: None,
                })
                .await?
        );
    }
    let rows = mailbox.pending(base.to_session).await?;
    assert_eq!(rows.len(), 2);
    assert_ne!(rows[0].id, rows[1].id);
    for row in rows {
        assert_eq!(row.from_session, base.from_session);
        assert_eq!(row.to_session, base.to_session);
        assert_eq!(row.message_type, "agent_recovery");
        assert_eq!(row.content, "synthetic relaunched notice");
        assert_eq!(row.delivered_at, None);
        assert_eq!(
            row.metadata,
            Some(
                json!({"child_session_id": base.from_session.to_string(), "run_id": run_id.to_string(), "event": "relaunched"})
            )
        );
    }
    assert!(mailbox.pending_wakes(base.to_session).await?.is_empty());
    assert!(wake.seen.lock().unwrap().is_empty());
    Ok(())
}

#[tokio::test]
async fn capability_expiry_notice_matches_existing_recovery_row() -> Result<()> {
    let fixture = Fixture::open().await?;
    let base = fixture.message().await?;
    let pool = Arc::new(fixture.pool);
    let wake = RecordingWake::new(pool.clone(), vec![], false);
    let mailbox = Mailbox::new(pool, wake.clone());
    let run_id = Uuid::new_v4();
    let expiry = 1_800_000_000_i64;
    let payload = format!(
        r#"{{"child_session_id": "{}", "dedupe_key": "1800000000", "event": "capability_expired", "run_id": "{run_id}"}}"#,
        base.from_session
    );
    let expected_id = Uuid::new_v5(
        &Uuid::NAMESPACE_URL,
        format!("gobby:agent-recovery:{}:{payload}", base.to_session).as_bytes(),
    );
    assert!(
        mailbox
            .write_capability_expiry(base.from_session, base.to_session, run_id, expiry)
            .await?
    );
    assert!(
        !mailbox
            .write_capability_expiry(base.from_session, base.to_session, run_id, expiry)
            .await?
    );
    let row = mailbox.get(expected_id).await?.unwrap();
    assert_eq!(row.from_session, base.from_session);
    assert_eq!(row.to_session, base.to_session);
    assert_eq!(
        row.content,
        format!(
            "Managed capability for run {run_id} expired at 1800000000 and could not be renewed; this seat cannot refresh its Gobby access."
        )
    );
    assert_eq!(row.priority, "normal");
    assert_eq!(row.message_type, "agent_recovery");
    assert_eq!(row.metadata, Some(serde_json::from_str(&payload)?));
    assert_eq!(row.delivered_at, None);
    assert_eq!(mailbox.pending_count(base.to_session).await?, 1);
    assert!(mailbox.pending_wakes(base.to_session).await?.is_empty());
    assert!(wake.seen.lock().unwrap().is_empty());
    Ok(())
}

#[tokio::test]
async fn delivery_batch_reads_known_rows_in_caller_transaction() -> Result<()> {
    let fixture = Fixture::open().await?;
    let first = fixture.message().await?;
    let second = Message {
        id: Uuid::new_v4(),
        message_type: "command_result".into(),
        ..first.clone()
    };
    fixture
        .pool
        .transaction(None, async |tx| {
            insert_in(tx, &first).await?;
            insert_in(tx, &second).await?;
            assert!(super::deliveries_in(tx, &[]).await?.is_empty());
            let mut rows =
                super::deliveries_in(tx, &[second.id, Uuid::new_v4(), first.id, second.id]).await?;
            rows.sort_by_key(|message| message.id);
            let mut expected = vec![first.clone(), second.clone()];
            expected.sort_by_key(|message| message.id);
            assert_eq!(rows, expected);
            Ok::<_, TransactionError>(())
        })
        .await?;
    Ok(())
}

#[tokio::test]
async fn close_delivery_is_idempotent_in_caller_transaction() -> Result<()> {
    let fixture = Fixture::open().await?;
    let message = fixture.message().await?;
    fixture
        .pool
        .transaction(None, async |tx| {
            insert_in(tx, &message).await?;
            assert!(super::close_delivery_in(tx, message.id).await?);
            let closed = get_in(tx, message.id).await?.unwrap();
            assert!(closed.delivered_at.is_some());
            assert!(!super::close_delivery_in(tx, message.id).await?);
            assert_eq!(get_in(tx, message.id).await?, Some(closed));
            assert!(!super::close_delivery_in(tx, Uuid::new_v4()).await?);
            Ok::<_, TransactionError>(())
        })
        .await?;
    Ok(())
}

#[tokio::test]
async fn close_delivery_rolls_back_with_caller_transaction() -> Result<()> {
    let fixture = Fixture::open().await?;
    let message = fixture.message().await?;
    fixture
        .pool
        .transaction(None, async |tx| insert_in(tx, &message).await)
        .await?;
    let aborted: Result<(), TransactionError> = fixture
        .pool
        .transaction(None, async |tx| {
            assert!(super::close_delivery_in(tx, message.id).await?);
            assert!(
                get_in(tx, message.id)
                    .await?
                    .unwrap()
                    .delivered_at
                    .is_some()
            );
            Err(TransactionError::Aborted)
        })
        .await;
    assert!(matches!(aborted, Err(TransactionError::Aborted)));
    let persisted = fixture
        .pool
        .transaction(None, async |tx| get_in(tx, message.id).await)
        .await?;
    assert_eq!(persisted, Some(message));
    Ok(())
}

#[test]
fn history_direction_parses_python_aliases() -> Result<()> {
    use super::HistoryDirection;

    assert_eq!(
        HistoryDirection::parse("received")?,
        HistoryDirection::Inbox
    );
    assert_eq!(HistoryDirection::parse(" INBOX ")?, HistoryDirection::Inbox);
    assert_eq!(HistoryDirection::parse("SeNt")?, HistoryDirection::Sent);
    assert_eq!(HistoryDirection::parse("all")?, HistoryDirection::All);
    Ok(())
}

#[test]
fn history_direction_rejects_unknown() {
    use super::HistoryDirection;

    let result = HistoryDirection::parse("sideways");
    assert!(result.is_err());
    let invalid = result.unwrap_err();
    assert_eq!(
        invalid.class(),
        gobby_core::domain_error::DomainErrorClass::Validation
    );
    assert_eq!(
        invalid.message(),
        "Invalid direction 'sideways'. Expected one of: all, inbox, received, sent"
    );
}

#[tokio::test]
async fn history_filters_and_pages_own_messages() -> Result<()> {
    use super::{HistoryDirection, HistoryQuery};

    let fixture = Fixture::open().await?;
    let inbox = fixture.message().await?;
    let seat = inbox.to_session;
    let sent = Message {
        id: Uuid::new_v4(),
        from_session: seat,
        to_session: inbox.from_session,
        sent_at: inbox.sent_at + TimeDelta::seconds(1),
        ..inbox.clone()
    };
    let delivered = Message {
        id: Uuid::new_v4(),
        sent_at: inbox.sent_at + TimeDelta::seconds(2),
        delivered_at: Some(inbox.sent_at + TimeDelta::seconds(3)),
        message_type: "command_result".into(),
        ..inbox.clone()
    };
    let pool = Arc::new(fixture.pool);
    pool.transaction(None, async |tx| {
        for message in [&sent, &inbox, &delivered] {
            insert_in(tx, message).await?;
        }
        Ok::<_, TransactionError>(())
    })
    .await?;
    let wake = RecordingWake::new(pool.clone(), vec![], false);
    let mailbox = Mailbox::new(pool, wake.clone());
    let query = HistoryQuery {
        direction: HistoryDirection::All,
        undelivered_only: false,
        message_type: None,
        limit: 10,
        offset: 0,
    };
    assert_eq!(
        mailbox.history(seat, query).await?,
        vec![delivered.clone(), sent.clone(), inbox.clone()]
    );
    assert_eq!(
        mailbox
            .history(
                seat,
                HistoryQuery {
                    direction: HistoryDirection::Inbox,
                    ..query
                },
            )
            .await?,
        vec![delivered.clone(), inbox.clone()]
    );
    assert_eq!(
        mailbox
            .history(
                seat,
                HistoryQuery {
                    direction: HistoryDirection::Sent,
                    ..query
                },
            )
            .await?,
        vec![sent.clone()]
    );
    assert_eq!(
        mailbox
            .history(
                seat,
                HistoryQuery {
                    undelivered_only: true,
                    ..query
                },
            )
            .await?,
        vec![sent.clone(), inbox.clone()]
    );
    assert_eq!(
        mailbox
            .history(
                seat,
                HistoryQuery {
                    message_type: Some("command_result"),
                    ..query
                },
            )
            .await?,
        vec![delivered.clone()]
    );
    assert_eq!(
        mailbox
            .history(
                seat,
                HistoryQuery {
                    limit: 1,
                    offset: 1,
                    ..query
                },
            )
            .await?,
        vec![sent.clone()]
    );
    assert!(
        mailbox
            .history(seat, HistoryQuery { limit: 0, ..query })
            .await?
            .is_empty()
    );
    assert!(wake.seen.lock().unwrap().is_empty());
    Ok(())
}

#[tokio::test]
async fn history_read_leaves_delivery_rows_unchanged() -> Result<()> {
    use super::{HistoryDirection, HistoryQuery};

    let fixture = Fixture::open().await?;
    let inbox = fixture.message().await?;
    let pool = Arc::new(fixture.pool);
    pool.transaction(None, async |tx| insert_in(tx, &inbox).await)
        .await?;
    let mailbox = Mailbox::new(pool.clone(), RecordingWake::new(pool, vec![], false));
    let query = HistoryQuery {
        direction: HistoryDirection::Inbox,
        undelivered_only: true,
        message_type: None,
        limit: 50,
        offset: 0,
    };
    assert_eq!(
        mailbox.history(inbox.to_session, query).await?,
        vec![inbox.clone()]
    );
    assert_eq!(mailbox.get(inbox.id).await?, Some(inbox));
    Ok(())
}

#[tokio::test]
async fn history_rejects_out_of_range_page() -> Result<()> {
    use super::{HistoryDirection, HistoryQuery};

    let fixture = Fixture::open().await?;
    let inbox = fixture.message().await?;
    let pool = Arc::new(fixture.pool);
    let mailbox = Mailbox::new(pool.clone(), RecordingWake::new(pool, vec![], false));
    let query = HistoryQuery {
        direction: HistoryDirection::Inbox,
        undelivered_only: true,
        message_type: None,
        limit: 50,
        offset: 0,
    };
    assert!(
        mailbox
            .history(
                inbox.to_session,
                HistoryQuery {
                    limit: u64::MAX,
                    ..query
                },
            )
            .await
            .is_err()
    );
    assert!(
        mailbox
            .history(
                inbox.to_session,
                HistoryQuery {
                    offset: u64::MAX,
                    ..query
                },
            )
            .await
            .is_err()
    );
    Ok(())
}

#[tokio::test]
async fn daemon_back_rolls_back_if_hold_commits_while_it_waits() -> Result<()> {
    assert_eq!(observe_daemon_back_after_fence(true).await?, None);
    Ok(())
}

#[tokio::test]
async fn daemon_back_rolls_back_if_stop_begins_while_it_waits() -> Result<()> {
    assert_eq!(observe_daemon_back_after_fence(false).await?, None);
    Ok(())
}

#[tokio::test]
async fn daemon_back_yields_to_hold_parked_after_its_foreign_keys() -> Result<()> {
    use std::time::Duration;

    let fixture = Fixture::open().await?;
    let back = Message {
        message_type: "daemon_notice".into(),
        content: "synthetic back".into(),
        ..fixture.message().await?
    };
    let hold = Message {
        id: Uuid::new_v4(),
        content: "synthetic hold".into(),
        sent_at: back.sent_at + TimeDelta::seconds(1),
        metadata: None,
        ..back.clone()
    };
    // This fixture trigger runs after the RI triggers and before the coordination trigger.
    fixture
        .client
        .batch_execute(
            "CREATE FUNCTION fixture_park_hold() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN PERFORM pg_advisory_xact_lock(27318); RETURN NEW; END; $$;
         CREATE TRIGGER a_fixture_park_hold AFTER INSERT ON inter_session_messages
           FOR EACH ROW WHEN (NEW.content = 'synthetic hold') EXECUTE FUNCTION fixture_park_hold();
         SELECT pg_advisory_lock(27318);",
        )
        .await?;
    let pool = Arc::new(fixture.pool);
    let sender = pool.get().await?;
    let wake = RecordingWake::new(pool.clone(), vec![back.id], false);
    let mailbox = Mailbox::new(pool.clone(), wake.clone());
    let observer = &fixture.client;
    let blocked = |count| async move {
        let mut polls = tokio::time::interval(Duration::from_millis(10));
        loop {
            polls.tick().await;
            let waiting: i64 = observer
                .query_one(
                    "SELECT count(*) FROM pg_stat_activity
                 WHERE datname = current_database() AND cardinality(pg_blocking_pids(pid)) > 0",
                    &[],
                )
                .await?
                .get(0);
            if waiting >= count {
                return anyhow::Ok(());
            }
        }
    };
    let send_hold = async {
        sender
            .execute(
                "INSERT INTO inter_session_messages
             (id, from_session, to_session, content, priority, sent_at, message_type)
             VALUES ($1, $2, $3, $4, $5, $6, $7)",
                &[
                    &hold.id,
                    &hold.from_session,
                    &hold.to_session,
                    &hold.content,
                    &hold.priority,
                    &hold.sent_at,
                    &hold.message_type,
                ],
            )
            .await
    };
    let send_back = async {
        blocked(1).await?;
        anyhow::Ok(
            mailbox
                .persist_and_dispatch_inner(
                    std::slice::from_ref(&back),
                    None,
                    Some(BackFence {
                        sender: back.from_session,
                        generation_started_at: back.sent_at,
                        hold_content: &hold.content,
                        is_stopping: &|| false,
                    }),
                )
                .await,
        )
    };
    let release = async {
        blocked(2).await?;
        fixture
            .client
            .query_one("SELECT pg_advisory_unlock(27318)", &[])
            .await?;
        anyhow::Ok(())
    };
    let (held, backed, released) = tokio::time::timeout(Duration::from_secs(15), async {
        tokio::join!(send_hold, send_back, release)
    })
    .await?;
    released?;
    let held = held.map_err(|error| error.code().map(|code| code.code().to_owned()));
    assert_eq!(held, Ok(1));
    assert!(backed??.is_none(), "HOLD must supersede the pending BACK");
    assert_eq!(mailbox.get(hold.id).await?, Some(hold));
    assert!(mailbox.get(back.id).await?.is_none());
    assert!(wake.seen.lock().unwrap().is_empty());
    Ok(())
}

async fn observe_daemon_back_after_fence(hold_wins: bool) -> Result<Option<Message>> {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    let fixture = Fixture::open().await?;
    let back = Message {
        message_type: "daemon_notice".into(),
        content: "synthetic back".into(),
        ..fixture.message().await?
    };
    let hold = Message {
        id: Uuid::new_v4(),
        content: "synthetic hold".into(),
        metadata: None,
        sent_at: back.sent_at + TimeDelta::seconds(1),
        ..back.clone()
    };
    let pool = Arc::new(fixture.pool);
    let wake = RecordingWake::new(pool.clone(), vec![back.id], false);
    let mailbox = Mailbox::new(pool, wake.clone());
    let stopping = AtomicBool::new(false);
    let is_stopping = || stopping.load(Ordering::SeqCst);
    let fence = |generation_started_at| BackFence {
        sender: back.from_session,
        generation_started_at,
        hold_content: &hold.content,
        is_stopping: &is_stopping,
    };

    fixture.client.batch_execute("BEGIN").await?;
    if hold_wins {
        // HOLD's immediate foreign key takes key-share on the system sender.
        fixture
            .client
            .execute(
                "INSERT INTO inter_session_messages
             (id, from_session, to_session, content, priority, sent_at, message_type)
             VALUES ($1, $2, $3, $4, $5, $6, $7)",
                &[
                    &hold.id,
                    &hold.from_session,
                    &hold.to_session,
                    &hold.content,
                    &hold.priority,
                    &hold.sent_at,
                    &hold.message_type,
                ],
            )
            .await?;
    } else {
        fixture
            .client
            .query_one(
                "SELECT id FROM sessions WHERE id = $1 FOR KEY SHARE",
                &[&back.from_session],
            )
            .await?;
    }
    let send = mailbox.persist_and_dispatch_inner(
        std::slice::from_ref(&back),
        None,
        Some(fence(back.sent_at)),
    );
    tokio::pin!(send);
    let waiting_on_sender = async {
        loop {
            let waiting: bool = fixture
                .client
                .query_one(
                    "SELECT EXISTS (SELECT 1 FROM pg_locks
                 WHERE NOT granted AND pg_backend_pid() = ANY(pg_blocking_pids(pid)))",
                    &[],
                )
                .await?
                .try_get(0)?;
            if waiting {
                return Ok::<(), tokio_postgres::Error>(());
            }
        }
    };
    tokio::select! {
        result = &mut send => panic!("BACK returned before waiting on the sender: {result:?}"),
        result = tokio::time::timeout(Duration::from_secs(5), waiting_on_sender) => result??,
    }
    stopping.store(!hold_wins, Ordering::SeqCst);
    fixture.client.batch_execute("COMMIT").await?;

    assert!(send.await?.is_none());
    let row_after_fence = mailbox.get(back.id).await?;
    assert!(wake.seen.lock().unwrap().is_empty());
    if hold_wins {
        assert_eq!(mailbox.get(hold.id).await?, Some(hold.clone()));
        let wakes = mailbox
            .persist_and_dispatch_inner(
                std::slice::from_ref(&back),
                None,
                Some(fence(hold.sent_at + TimeDelta::seconds(1))),
            )
            .await?
            .expect("a previous generation's HOLD permits BACK");
        assert_eq!(wakes.len(), 1);
        assert_eq!(*wake.seen.lock().unwrap(), [back.id]);
    }
    Ok(row_after_fence)
}

async fn register_mailbox_reply(fixture: &Fixture, reply: &Message) -> Result<(String, Uuid)> {
    use crate::coordination_wait::{CoordinationWaits, WaitCondition, WaitRequest};

    let machine = fixture
        .client
        .query_one(
            "SELECT machine_id FROM sessions WHERE id = $1",
            &[&reply.to_session],
        )
        .await?
        .try_get(0)?;
    let wait = CoordinationWaits(&fixture.pool)
        .register(WaitRequest {
            waiter: reply.to_session,
            owner: reply.from_session,
            condition: WaitCondition::Reply,
            timeout_seconds: 600.0,
        })
        .await?;
    Ok((wait.id, machine))
}

#[tokio::test]
async fn coordination_completion_persists_python_reply_payload() -> Result<()> {
    let fixture = Fixture::open().await?;
    let reply = fixture.message().await?;
    let (wait_id, machine) = register_mailbox_reply(&fixture, &reply).await?;
    fixture
        .client
        .execute(
            "UPDATE coordination_waits SET expires_at = '2040-01-02T03:04:05.123400+00:00'
             WHERE id = $1",
            &[&wait_id],
        )
        .await?;
    fixture
        .pool
        .transaction(None, async |tx| insert_in(tx, &reply).await)
        .await?;
    let pool = Arc::new(fixture.pool);
    let wake = RecordingWake::new(pool.clone(), vec![], false);
    let mailbox = Mailbox::new(pool, wake.clone());

    let id = mailbox
        .write_coordination_completion(&wait_id, reply.to_session, machine)
        .await?
        .ok_or_else(|| anyhow::anyhow!("terminal reply produced no durable completion"))?;
    let row = mailbox.get(id).await?.unwrap();
    let content = format!("Coordination wait {wait_id}: replied");
    assert_eq!(row.from_session, reply.to_session);
    assert_eq!(row.to_session, reply.to_session);
    assert_eq!(row.content, content);
    assert_eq!(row.message_type, "completion_notification");
    assert_eq!(row.priority, "normal");
    assert_eq!(row.delivered_at, None);
    assert_eq!(
        row.metadata,
        Some(json!({
            "success": true,
            "wait_id": wait_id,
            "owner_session_id": reply.from_session,
            "outcome": "replied",
            "completed": true,
            "notification_registered": false,
            "expires_at": "2040-01-02T03:04:05.123400+00:00",
            "matched_status": null,
            "message_id": reply.id,
            "completion_id": wait_id,
            "completion_message": content,
        }))
    );
    assert!(wake.seen.lock().unwrap().is_empty());
    Ok(())
}

#[tokio::test]
async fn coordination_completion_refuses_wrong_binding_and_waiting_row() -> Result<()> {
    use crate::coordination_wait::CoordinationWaits;

    let fixture = Fixture::open().await?;
    let reply = fixture.message().await?;
    let (wait_id, machine) = register_mailbox_reply(&fixture, &reply).await?;
    let pool = Arc::new(fixture.pool);
    let wake = RecordingWake::new(pool.clone(), vec![], false);
    let mailbox = Mailbox::new(pool.clone(), wake);

    assert_eq!(
        mailbox
            .write_coordination_completion(&wait_id, reply.to_session, machine)
            .await?,
        None
    );
    CoordinationWaits(&pool)
        .cancel(&wait_id, reply.to_session)
        .await?;
    for (id, recipient, machine) in [
        (wait_id.as_str(), reply.from_session, machine),
        (wait_id.as_str(), reply.to_session, Uuid::new_v4()),
        ("missing-wait", reply.to_session, machine),
    ] {
        assert_eq!(
            mailbox
                .write_coordination_completion(id, recipient, machine)
                .await?,
            None
        );
    }
    assert_eq!(mailbox.pending_count(reply.to_session).await?, 0);
    assert_eq!(mailbox.pending_count(reply.from_session).await?, 0);
    Ok(())
}

#[tokio::test]
async fn coordination_completion_reuses_read_notice_before_wait_acknowledgment() -> Result<()> {
    use crate::coordination_wait::CoordinationWaits;

    let fixture = Fixture::open().await?;
    let reply = fixture.message().await?;
    let (wait_id, machine) = register_mailbox_reply(&fixture, &reply).await?;
    let waiter = reply.to_session;
    let pool = Arc::new(fixture.pool);
    let waits = CoordinationWaits(&pool);
    waits.cancel(&wait_id, waiter).await?;
    let mut unrelated = reply.clone();
    unrelated.from_session = waiter;
    unrelated.message_type = "completion_notification".into();
    unrelated.content = format!("Coordination wait {wait_id}: cancelled");
    unrelated.metadata = Some(json!({"completion_id": wait_id}));
    unrelated.delivered_at = Some(Utc::now());
    pool.transaction(None, async |tx| insert_in(tx, &unrelated).await)
        .await?;

    let wake = RecordingWake::new(pool.clone(), vec![], false);
    let first = Mailbox::new(pool.clone(), wake.clone());
    let id = first
        .write_coordination_completion(&wait_id, waiter, machine)
        .await?
        .ok_or_else(|| anyhow::anyhow!("no durable completion before acknowledgment"))?;
    assert_ne!(id, unrelated.id);

    drop(first);
    assert!(
        pool.transaction(None, async |tx| super::close_delivery_in(tx, id).await)
            .await?
    );
    assert!(waits.pending_ids(machine).await?.contains(&wait_id));

    let restarted = Mailbox::new(pool.clone(), wake);
    assert_eq!(
        restarted
            .write_coordination_completion(&wait_id, waiter, machine)
            .await?,
        Some(id)
    );
    assert_eq!(restarted.pending_count(waiter).await?, 0);
    assert!(waits.mark_delivered(&wait_id, machine).await?);
    assert_eq!(
        restarted
            .write_coordination_completion(&wait_id, waiter, machine)
            .await?,
        None
    );
    Ok(())
}

#[tokio::test]
async fn coordination_completion_concurrent_writers_share_one_row() -> Result<()> {
    use crate::coordination_wait::CoordinationWaits;

    let fixture = Fixture::open().await?;
    let reply = fixture.message().await?;
    let (wait_id, machine) = register_mailbox_reply(&fixture, &reply).await?;
    let waiter = reply.to_session;
    let pool = Arc::new(fixture.pool);
    CoordinationWaits(&pool).cancel(&wait_id, waiter).await?;
    let wake = RecordingWake::new(pool.clone(), vec![], false);
    let first = Mailbox::new(pool.clone(), wake.clone());
    let second = Mailbox::new(pool, wake);

    let (left, right) = tokio::try_join!(
        first.write_coordination_completion(&wait_id, waiter, machine),
        second.write_coordination_completion(&wait_id, waiter, machine),
    )?;
    let id =
        left.ok_or_else(|| anyhow::anyhow!("concurrent delivery produced no durable completion"))?;
    assert_eq!(right, Some(id));
    let pending = first.pending(waiter).await?;
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].id, id);
    Ok(())
}

struct CommittedCoordinationWake {
    pool: Arc<gobby_core::postgres_pool::Pool>,
    recorded: Arc<RecordingWake>,
}

impl super::WakeDispatcher for CommittedCoordinationWake {
    fn dispatch<'a>(
        &'a self,
        messages: &'a [Message],
    ) -> gobby_core::route_family::BoxFut<
        'a,
        Result<Vec<super::WakeOutcome>, gobby_core::domain_error::DomainError>,
    > {
        Box::pin(async move {
            self.pool
                .transaction(None, async |tx| {
                    for message in messages {
                        let committed = get_in(tx, message.id).await?;
                        assert_eq!(
                            committed.as_ref(),
                            Some(message),
                            "wake requires the committed notice"
                        );
                    }
                    Ok::<_, TransactionError>(())
                })
                .await
                .map_err(gobby_core::domain_error::DomainError::internal)?;
            <RecordingWake as super::WakeDispatcher>::dispatch(&self.recorded, messages).await
        })
    }
}

#[tokio::test]
async fn coordination_callback_dispatches_only_the_committed_notice() -> Result<()> {
    use crate::coordination_wait::CoordinationWaits;

    let fixture = Fixture::open().await?;
    let reply = fixture.message().await?;
    let (wait_id, machine) = register_mailbox_reply(&fixture, &reply).await?;
    let waiter = reply.to_session;
    let pool = Arc::new(fixture.pool);
    let waits = CoordinationWaits(&pool);
    // Keep the resolving reply pending to verify dispatch selects only the coordination notice.
    pool.transaction(None, async |tx| insert_in(tx, &reply).await)
        .await?;
    let wake = RecordingWake::new(pool.clone(), vec![], false);
    let mailbox = Mailbox::new(
        pool.clone(),
        Arc::new(CommittedCoordinationWake {
            pool: pool.clone(),
            recorded: wake.clone(),
        }),
    );

    assert!(
        mailbox
            .deliver_coordination_completion(&wait_id, waiter, machine)
            .await?,
        "committed completion did not satisfy delivery"
    );
    let pending = mailbox.pending(waiter).await?;
    let notice = pending
        .iter()
        .find(|message| message.message_type == "completion_notification")
        .ok_or_else(|| anyhow::anyhow!("missing committed coordination notice"))?;
    assert_eq!(notice.to_session, waiter);
    assert_eq!(notice.from_session, waiter);
    assert_eq!(*wake.seen.lock().unwrap(), vec![notice.id]);
    assert!(waits.pending_ids(machine).await?.contains(&wait_id));
    Ok(())
}

#[tokio::test]
async fn coordination_callback_counts_durable_notice_after_dispatch_failure() -> Result<()> {
    use crate::coordination_wait::CoordinationWaits;

    let fixture = Fixture::open().await?;
    let reply = fixture.message().await?;
    let (wait_id, machine) = register_mailbox_reply(&fixture, &reply).await?;
    let waiter = reply.to_session;
    let pool = Arc::new(fixture.pool);
    CoordinationWaits(&pool).cancel(&wait_id, waiter).await?;
    let wake = RecordingWake::new(pool.clone(), vec![], true);
    let mailbox = Mailbox::new(pool, wake.clone());

    assert!(
        mailbox
            .deliver_coordination_completion(&wait_id, waiter, machine)
            .await?,
        "wake failure discarded durable delivery"
    );
    let pending = mailbox.pending(waiter).await?;
    assert_eq!(pending.len(), 1);
    assert_eq!(*wake.seen.lock().unwrap(), vec![pending[0].id]);
    Ok(())
}

#[tokio::test]
async fn coordination_callback_skips_wakes_for_read_and_ineligible_waits() -> Result<()> {
    use crate::coordination_wait::CoordinationWaits;

    let fixture = Fixture::open().await?;
    let reply = fixture.message().await?;
    let (wait_id, machine) = register_mailbox_reply(&fixture, &reply).await?;
    let waiter = reply.to_session;
    let pool = Arc::new(fixture.pool);
    let waits = CoordinationWaits(&pool);
    let wake = RecordingWake::new(pool.clone(), vec![], false);
    let mailbox = Mailbox::new(pool.clone(), wake.clone());
    assert!(
        !mailbox
            .deliver_coordination_completion(&wait_id, waiter, machine)
            .await?
    );
    waits.cancel(&wait_id, waiter).await?;
    for (recipient, local_machine) in [(reply.from_session, machine), (waiter, Uuid::new_v4())] {
        assert!(
            !mailbox
                .deliver_coordination_completion(&wait_id, recipient, local_machine)
                .await?
        );
    }
    assert!(
        !mailbox
            .deliver_coordination_completion("unknown-wait", waiter, machine)
            .await?
    );
    assert_eq!(mailbox.pending_count(waiter).await?, 0);
    assert_eq!(mailbox.pending_count(reply.from_session).await?, 0);
    assert!(wake.seen.lock().unwrap().is_empty());

    let id = mailbox
        .write_coordination_completion(&wait_id, waiter, machine)
        .await?
        .unwrap();
    assert!(
        pool.transaction(None, async |tx| super::close_delivery_in(tx, id).await)
            .await?
    );
    assert!(
        mailbox
            .deliver_coordination_completion(&wait_id, waiter, machine)
            .await?,
        "read notice did not satisfy durable delivery"
    );
    assert_eq!(mailbox.pending_count(waiter).await?, 0);
    assert!(wake.seen.lock().unwrap().is_empty());
    Ok(())
}

#[tokio::test]
async fn coordination_callback_propagates_failed_mailbox_persistence() -> Result<()> {
    use crate::coordination_wait::CoordinationWaits;

    let fixture = Fixture::open().await?;
    let reply = fixture.message().await?;
    let (wait_id, machine) = register_mailbox_reply(&fixture, &reply).await?;
    let waiter = reply.to_session;
    fixture.client.execute(
        "ALTER TABLE inter_session_messages ADD CHECK (message_type <> 'completion_notification') NOT VALID",
        &[],
    ).await?;
    let pool = Arc::new(fixture.pool);
    let waits = CoordinationWaits(&pool);
    waits.cancel(&wait_id, waiter).await?;
    let wake = RecordingWake::new(pool.clone(), vec![], false);
    let mailbox = Mailbox::new(pool.clone(), wake.clone());

    assert!(
        mailbox
            .deliver_coordination_completion(&wait_id, waiter, machine)
            .await
            .is_err(),
        "mailbox persistence error did not reach the caller"
    );
    assert_eq!(mailbox.pending_count(waiter).await?, 0);
    assert!(wake.seen.lock().unwrap().is_empty());
    assert!(waits.pending_ids(machine).await?.contains(&wait_id));
    Ok(())
}
