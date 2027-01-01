use std::time::Duration;

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use gobby_agents::coordination_wait::{
    CoordinationWaits, WaitCondition, WaitError, WaitOutcome, WaitRequest,
};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_test_support::database::start_migrated_run_database;
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use serde_json::{Value, json};
use uuid::Uuid;

/// Sorts before [`WAITER`], so a refresh locks the owner's session first.
const OWNER: Uuid = Uuid::from_u128(1);
const WAITER: Uuid = Uuid::from_u128(2);
const MACHINE: Uuid = Uuid::from_u128(3);
const USER: Uuid = Uuid::from_u128(4);
const PROJECT: Uuid = Uuid::from_u128(5);
const FOREIGN: Uuid = Uuid::from_u128(6);

fn with_db(test: impl AsyncFnOnce(&Pool) -> Result<()>) -> Result<()> {
    with_run_database(async |pool, _| test(pool).await)
}

fn with_run_database(test: impl AsyncFnOnce(&Pool, &str) -> Result<()>) -> Result<()> {
    let url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
    let identity = schema_identity();
    let database = start_migrated_run_database(
        &guard,
        identity.runner_protocol_version,
        &identity.root_hash,
        |url| {
            let mut client = connect_readwrite_without_grant(url)?;
            SchemaRunner::new(&mut client, "public")?.apply()?;
            Ok(())
        },
    )?;
    let result = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let pool = Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 4,
                    application_name: "gobby-gdaemon-coordination-wait-test".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )?;
            let client = pool.get().await?;
            client.batch_execute(&format!(
                "INSERT INTO users (id, email, name, password_hash)
                   VALUES ('{USER}', 'waits@example.test', 'Fixture', 'fixture');
                 INSERT INTO machines (id, owner_user_id) VALUES ('{MACHINE}', '{USER}');
                 INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'coordination-fixture');
                 INSERT INTO sessions (id, external_id, machine_id, source, project_id, status) VALUES
                   ('{WAITER}', 'waiter', '{MACHINE}', 'codex', '{PROJECT}', 'active'),
                   ('{OWNER}', 'owner', '{MACHINE}', 'codex', '{PROJECT}', 'active');"
            )).await?;
            drop(client);
            test(&pool, database.url()).await
        });
    database.teardown()?;
    result
}

fn request(condition: WaitCondition<'_>) -> WaitRequest<'_> {
    WaitRequest {
        waiter: WAITER,
        owner: OWNER,
        condition,
        timeout_seconds: 900.0,
    }
}

/// Wait for actual lock contention in this test's private database.
async fn blocked_connections(observer: &tokio_postgres::Client, count: i64) -> Result<()> {
    loop {
        let blocked: i64 = observer
            .query_one(
                "SELECT count(*) FROM pg_stat_activity
                 WHERE datname = current_database() AND cardinality(pg_blocking_pids(pid)) > 0",
                &[],
            )
            .await?
            .get(0);
        if blocked >= count {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn send(pool: &Pool, sequence: u128, kind: &str, metadata: Option<Value>) -> Result<String> {
    let id = Uuid::from_u128(sequence);
    // The sender clock can be far behind the database clock. Commit order decides replies.
    pool.get()
        .await?
        .execute(
            "INSERT INTO inter_session_messages
         (id, from_session, to_session, content, sent_at, message_type, metadata_json)
         VALUES ($1, $2, $3, 'fixture', '2000-01-01T00:00:00Z'::timestamptz, $4, $5)",
            &[&id, &OWNER, &WAITER, &kind, &metadata],
        )
        .await?;
    Ok(id.to_string())
}

#[test]
fn duplicate_live_registration_keeps_canonical_identity_and_original_deadline() -> Result<()> {
    with_db(async |pool| {
        let waits = CoordinationWaits(pool);
        let first_request = request(WaitCondition::Statuses(&["waiting", "idle", "idle"]));
        let first = waits
            .register(first_request)
            .await
            .expect("first wait registers");
        let duplicate = waits
            .register(WaitRequest {
                condition: WaitCondition::Statuses(&["idle", "waiting"]),
                timeout_seconds: 10.0,
                ..first_request
            })
            .await
            .expect("duplicate returns the live wait");
        assert_eq!(first.outcome, WaitOutcome::Waiting);
        assert_eq!(duplicate, first);
        let stored = pool
            .get()
            .await?
            .query_one(
                "SELECT condition_key, expires_at, statuses FROM coordination_waits WHERE id = $1",
                &[&first.id],
            )
            .await?;
        assert_eq!(stored.get::<_, String>(0), r#"[null,["idle","waiting"]]"#);
        assert_eq!(stored.get::<_, DateTime<Utc>>(1), first.expires_at);
        assert_eq!(stored.get::<_, Vec<String>>(2), ["idle", "waiting"]);
        Ok(())
    })
}

#[test]
fn registration_resolves_current_status_with_persisted_completion() -> Result<()> {
    with_db(async |pool| {
        let wait = CoordinationWaits(pool)
            .register(request(WaitCondition::Statuses(&["active"])))
            .await
            .expect("already-matched status resolves at registration");
        assert_eq!(wait.outcome, WaitOutcome::StatusMatched);
        assert_eq!(wait.matched_status.as_deref(), Some("active"));
        assert!(wait.completed_at.is_some());
        let stored: String = pool
            .get()
            .await?
            .query_one(
                "SELECT outcome FROM coordination_waits WHERE id = $1",
                &[&wait.id],
            )
            .await?
            .get(0);
        assert_eq!(stored, "status_matched");
        Ok(())
    })
}

#[test]
fn a_keyed_release_is_consumed_once_across_registrations() -> Result<()> {
    with_db(async |pool| {
        let waits = CoordinationWaits(pool);
        let request = request(WaitCondition::Key("gate"));
        let old = send(
            pool,
            20,
            "coordination_release",
            Some(json!({"coordination_key":"gate"})),
        )
        .await?;
        let first = waits
            .register(request)
            .await
            .expect("committed release resolves immediately");
        assert_eq!(first.outcome, WaitOutcome::Released);
        assert_eq!(first.message_id.as_deref(), Some(old.as_str()));
        let next = waits
            .register(request)
            .await
            .expect("new wait after terminal outcome");
        assert_ne!(next.id, first.id);
        assert_eq!(next.outcome, WaitOutcome::Waiting);
        let new = send(
            pool,
            21,
            "coordination_release",
            Some(json!({"coordination_key":"gate"})),
        )
        .await?;
        let released = waits
            .refresh(&next.id, MACHINE)
            .await
            .expect("refresh succeeds")
            .expect("wait exists");
        assert_eq!(released.outcome, WaitOutcome::Released);
        assert_eq!(released.message_id.as_deref(), Some(new.as_str()));
        assert!(released.completed_at.is_some());
        Ok(())
    })
}

#[test]
fn reply_completion_uses_commit_order_and_ignores_daemon_receipts() -> Result<()> {
    with_db(async |pool| {
        let waits = CoordinationWaits(pool);
        send(pool, 30, "message", None).await?;
        let wait = waits
            .register(request(WaitCondition::Reply))
            .await
            .expect("reply wait registers");
        assert_eq!(wait.outcome, WaitOutcome::Waiting);
        send(pool, 31, "agent_started", None).await?;
        send(pool, 32, "agent_recovery", None).await?;
        let after_receipts = waits
            .refresh(&wait.id, MACHINE)
            .await
            .expect("refresh succeeds");
        assert_eq!(
            after_receipts.as_ref().map(|row| row.outcome),
            Some(WaitOutcome::Waiting)
        );
        let id = send(pool, 33, "message", None).await?;
        let replied = waits
            .refresh(&wait.id, MACHINE)
            .await
            .expect("refresh succeeds")
            .expect("wait exists");
        assert_eq!(replied.outcome, WaitOutcome::Replied);
        assert_eq!(replied.message_id.as_deref(), Some(id.as_str()));
        Ok(())
    })
}

#[test]
fn concurrent_reply_registration_respects_both_commit_orders() -> Result<()> {
    with_db(async |pool| {
        let waits = CoordinationWaits(pool);
        let mut holder = pool.get().await?;
        let observer = pool.get().await?;
        let old = holder.transaction().await?;
        old.execute(
            "INSERT INTO inter_session_messages
             (id, from_session, to_session, content, sent_at, message_type)
             VALUES (gen_random_uuid(), $1, $2, 'fixture', NOW(), 'message')",
            &[&OWNER, &WAITER],
        )
        .await?;
        let commit_message = async {
            blocked_connections(&observer, 1).await?;
            old.commit().await?;
            anyhow::Ok(())
        };
        let (registered, committed) = tokio::time::timeout(Duration::from_secs(15), async {
            tokio::join!(
                waits.register(request(WaitCondition::Reply)),
                commit_message
            )
        })
        .await
        .context("the message-first order did not finish")?;
        committed?;
        let waiting = registered?;
        assert_eq!(waiting.outcome, WaitOutcome::Waiting);
        waits.cancel(&waiting.id, WAITER).await?;

        // Now park a fresh registration after it takes the owner lock, before its wait exists.
        let gate = holder.transaction().await?;
        gate.batch_execute("LOCK TABLE coordination_waits IN SHARE MODE")
            .await?;
        let reply = async {
            blocked_connections(&observer, 1).await?;
            send(pool, 34, "message", None).await
        };
        let release = async {
            blocked_connections(&observer, 2).await?;
            gate.commit().await?;
            anyhow::Ok(())
        };
        let (registered, sent, released) = tokio::time::timeout(Duration::from_secs(15), async {
            tokio::join!(
                waits.register(request(WaitCondition::Reply)),
                reply,
                release
            )
        })
        .await
        .context("the registration-first order did not finish")?;
        released?;
        let reply = sent?;
        let registered = registered?;
        let resolved = waits
            .refresh(&registered.id, MACHINE)
            .await?
            .context("reply wait exists")?;
        assert_eq!(resolved.outcome, WaitOutcome::Replied);
        assert_eq!(resolved.message_id.as_deref(), Some(reply.as_str()));
        Ok(())
    })
}

#[test]
fn owner_end_and_expired_deadline_resolve_distinct_outcomes() -> Result<()> {
    with_db(async |pool| {
        let waits = CoordinationWaits(pool);
        let timed = waits
            .register(request(WaitCondition::Key("deadline")))
            .await
            .expect("timeout wait registers");
        let ended = waits
            .register(request(WaitCondition::Reply))
            .await
            .expect("owner-end wait registers");
        let client = pool.get().await?;
        client
            .execute(
                "UPDATE coordination_waits SET expires_at = '2000-01-01T00:00:00Z' WHERE id = $1",
                &[&timed.id],
            )
            .await?;
        assert_eq!(waits.refresh(&timed.id, FOREIGN).await, Ok(None));
        let timeout = waits
            .refresh(&timed.id, MACHINE)
            .await
            .expect("refresh succeeds")
            .expect("wait exists");
        assert_eq!(timeout.outcome, WaitOutcome::Timeout);
        assert!(timeout.completed_at.is_some());
        client
            .execute(
                "UPDATE sessions SET status = 'completed' WHERE id = $1",
                &[&OWNER],
            )
            .await?;
        let owner_ended = waits
            .refresh(&ended.id, MACHINE)
            .await
            .expect("refresh succeeds")
            .expect("wait exists");
        assert_eq!(owner_ended.outcome, WaitOutcome::OwnerEnded);
        assert!(owner_ended.completed_at.is_some());
        Ok(())
    })
}

#[test]
fn cancellation_checks_waiter_and_keeps_an_outcome_that_already_won() -> Result<()> {
    with_db(async |pool| {
        let waits = CoordinationWaits(pool);
        let request = request(WaitCondition::Reply);
        let first = waits.register(request).await.expect("first wait registers");
        assert_eq!(
            waits.cancel(&first.id, OWNER).await,
            Err(WaitError::NotOwned)
        );
        let cancelled = waits
            .cancel(&first.id, WAITER)
            .await
            .expect("waiter can cancel");
        assert_eq!(cancelled.outcome, WaitOutcome::Cancelled);
        assert!(cancelled.completed_at.is_some());
        let second = waits
            .register(request)
            .await
            .expect("registration after cancel");
        send(pool, 40, "message", None).await?;
        let settled = waits
            .cancel(&second.id, WAITER)
            .await
            .expect("settled wait remains visible");
        assert_eq!(settled.outcome, WaitOutcome::Replied);
        Ok(())
    })
}

#[test]
fn invalid_requests_do_not_create_waits_and_background_waits_require_self() -> Result<()> {
    with_db(async |pool| {
        let waits = CoordinationWaits(pool);
        for (invalid, expected) in [
            (
                request(WaitCondition::Key(" ")),
                WaitError::InvalidCondition,
            ),
            (
                request(WaitCondition::Statuses(&["invented"])),
                WaitError::InvalidCondition,
            ),
            (
                request(WaitCondition::Statuses(&[])),
                WaitError::InvalidCondition,
            ),
            (
                request(WaitCondition::Background("external")),
                WaitError::InvalidOwner,
            ),
            (
                WaitRequest {
                    owner: WAITER,
                    ..request(WaitCondition::Reply)
                },
                WaitError::InvalidOwner,
            ),
            (
                WaitRequest {
                    owner: FOREIGN,
                    ..request(WaitCondition::Reply)
                },
                WaitError::MissingOwner,
            ),
            (
                WaitRequest {
                    waiter: FOREIGN,
                    ..request(WaitCondition::Reply)
                },
                WaitError::MissingWaiter,
            ),
            (
                WaitRequest {
                    timeout_seconds: f64::NAN,
                    ..request(WaitCondition::Reply)
                },
                WaitError::InvalidTimeout,
            ),
            (
                WaitRequest {
                    timeout_seconds: 3601.0,
                    ..request(WaitCondition::Reply)
                },
                WaitError::InvalidTimeout,
            ),
        ] {
            assert_eq!(waits.register(invalid).await, Err(expected));
        }
        let count: i64 = pool
            .get()
            .await?
            .query_one("SELECT count(*) FROM coordination_waits", &[])
            .await?
            .get(0);
        assert_eq!(count, 0);
        let background = waits
            .register(WaitRequest {
                owner: WAITER,
                ..request(WaitCondition::Background("build"))
            })
            .await
            .expect("self-owned background wait registers");
        assert_eq!(background.outcome, WaitOutcome::Waiting);
        let stored: String = pool
            .get()
            .await?
            .query_one(
                "SELECT condition_key FROM coordination_waits WHERE id = $1",
                &[&background.id],
            )
            .await?
            .get(0);
        assert_eq!(stored, r#"["build",null]"#);
        Ok(())
    })
}

#[test]
fn registration_waits_for_the_owner_transaction_then_sees_its_status() -> Result<()> {
    with_db(async |pool| {
        let waits = CoordinationWaits(pool);
        let mut owner = pool.get().await?;
        let tx = owner.transaction().await?;
        let backend: i32 = tx.query_one("SELECT pg_backend_pid()", &[]).await?.get(0);
        tx.execute(
            "UPDATE sessions SET status = 'idle' WHERE id = $1",
            &[&OWNER],
        )
        .await?;
        let observer = pool.get().await?;
        let mut registration =
            std::pin::pin!(waits.register(request(WaitCondition::Statuses(&["idle"]))));
        let observed_lock = async {
            loop {
                let is_blocked: bool = observer
                    .query_one(
                        "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
                      WHERE datname = current_database() AND $1 = ANY(pg_blocking_pids(pid)))",
                        &[&backend],
                    )
                    .await?
                    .get(0);
                if is_blocked {
                    return Ok::<_, tokio_postgres::Error>(());
                }
            }
        };
        tokio::select! {
            result = &mut registration => panic!("registration returned before the owner committed: {result:?}"),
            observed = tokio::time::timeout(Duration::from_secs(5), observed_lock) => observed??,
        }
        tx.commit().await?;
        let wait = registration.await.expect("register after owner commits");
        assert_eq!(wait.outcome, WaitOutcome::StatusMatched);
        assert_eq!(wait.matched_status.as_deref(), Some("idle"));
        Ok(())
    })
}

#[test]
fn refresh_rechecks_machine_after_waiting_on_the_owner() -> Result<()> {
    with_db(async |pool| {
        let waits = CoordinationWaits(pool);
        let wait = waits
            .register(request(WaitCondition::Key("move")))
            .await
            .expect("wait registers before the waiter moves");
        let mut owner = pool.get().await?;
        owner
            .execute(
                "INSERT INTO machines (id, owner_user_id) VALUES ($1, $2)",
                &[&FOREIGN, &USER],
            )
            .await?;
        owner
            .execute(
                "UPDATE coordination_waits SET expires_at = '2000-01-01T00:00:00Z' WHERE id = $1",
                &[&wait.id],
            )
            .await?;
        let tx = owner.transaction().await?;
        let owner_backend: i32 = tx.query_one("SELECT pg_backend_pid()", &[]).await?.get(0);
        tx.query_one(
            "SELECT id FROM sessions WHERE id = $1 FOR UPDATE",
            &[&OWNER],
        )
        .await?;
        let observer = pool.get().await?;
        let mut refresh = std::pin::pin!(waits.refresh(&wait.id, MACHINE));
        let move_waiter = async {
            loop {
                let blocked: bool = observer
                    .query_one(
                        "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
                      WHERE datname = current_database() AND $1 = ANY(pg_blocking_pids(pid)))",
                        &[&owner_backend],
                    )
                    .await?
                    .get(0);
                if blocked {
                    break;
                }
            }
            observer
                .execute(
                    "UPDATE sessions SET machine_id = $1 WHERE id = $2",
                    &[&FOREIGN, &WAITER],
                )
                .await
        };
        let moved = tokio::select! {
            result = &mut refresh => panic!("refresh returned while the owner was locked: {result:?}"),
            moved = tokio::time::timeout(Duration::from_secs(5), move_waiter) => moved??,
        };
        assert_eq!(moved, 1);
        tx.commit().await?;
        let result = refresh.await.expect("refresh returns a scoped result");
        let stored = observer
            .query_one(
                "SELECT outcome, completed_at FROM coordination_waits WHERE id = $1",
                &[&wait.id],
            )
            .await?;
        assert_eq!(
            (
                result.is_none(),
                stored.get::<_, String>(0).as_str(),
                stored.get::<_, Option<DateTime<Utc>>>(1)
            ),
            (true, "waiting", None),
        );
        Ok(())
    })
}

#[test]
fn reciprocal_wait_registrations_both_commit() -> Result<()> {
    with_db(async |pool| {
        let mut gate = pool.get().await?;
        let observer = pool.get().await?;
        let gate = gate.transaction().await?;
        // Both registrations acquire their owner row before attempting this table write.
        gate.batch_execute("LOCK TABLE coordination_waits IN SHARE MODE")
            .await?;
        let waits = CoordinationWaits(pool);
        let forward = request(WaitCondition::Reply);
        let reverse = WaitRequest {
            owner: WAITER,
            waiter: OWNER,
            ..forward
        };
        let release = async {
            blocked_connections(&observer, 2).await?;
            gate.commit().await?;
            anyhow::Ok(())
        };
        let (forward, reverse, released) = tokio::time::timeout(Duration::from_secs(15), async {
            tokio::join!(waits.register(forward), waits.register(reverse), release)
        })
        .await
        .context("the reciprocal registrations did not finish")?;
        released?;
        let stored: i64 = observer
            .query_one("SELECT count(*) FROM coordination_waits", &[])
            .await?
            .get(0);
        assert_eq!(
            (
                forward.map(|wait| wait.outcome),
                reverse.map(|wait| wait.outcome),
                stored
            ),
            (Ok(WaitOutcome::Waiting), Ok(WaitOutcome::Waiting), 2)
        );
        Ok(())
    })
}

#[test]
fn refreshing_delivery_and_a_reverse_message_both_commit() -> Result<()> {
    with_db(async |pool| {
        let waits = CoordinationWaits(pool);
        let wait = waits.register(request(WaitCondition::Reply)).await?;
        let mut holder = pool.get().await?;
        let sender = pool.get().await?;
        let observer = pool.get().await?;
        let gate = holder.transaction().await?;
        // The refresh takes OWNER first and waits for WAITER before resolving the wait.
        gate.execute(
            "UPDATE sessions SET updated_at = NOW() WHERE id = $1",
            &[&WAITER],
        )
        .await?;
        let send = async {
            blocked_connections(&observer, 1).await?;
            anyhow::Ok(
                sender
                    .execute(
                        "INSERT INTO inter_session_messages
                 (id, from_session, to_session, content, sent_at, message_type)
                 VALUES (gen_random_uuid(), $1, $2, 'fixture', NOW(), 'message')",
                        &[&WAITER, &OWNER],
                    )
                    .await,
            )
        };
        let release = async {
            blocked_connections(&observer, 2).await?;
            gate.commit().await?;
            anyhow::Ok(())
        };
        let (refreshed, sent, released) = tokio::time::timeout(Duration::from_secs(15), async {
            tokio::join!(waits.refresh(&wait.id, MACHINE), send, release)
        })
        .await
        .context("the refresh and reverse message did not finish")?;
        released?;
        let sent = sent?.map_err(|error| error.code().map(|code| code.code().to_owned()));
        let stored: i64 = observer
            .query_one("SELECT count(*) FROM inter_session_messages", &[])
            .await?
            .get(0);
        assert_eq!(
            (
                refreshed.map(|wait| wait.map(|wait| wait.outcome)),
                sent,
                stored
            ),
            (Ok(Some(WaitOutcome::Waiting)), Ok(1), 1)
        );
        Ok(())
    })
}

#[test]
fn recovery_lists_only_local_undelivered_waits() -> Result<()> {
    with_db(async |pool| {
        let waits = CoordinationWaits(pool);
        let waiting = waits
            .register(request(WaitCondition::Key("pending")))
            .await?;
        let terminal = waits
            .register(request(WaitCondition::Key("terminal")))
            .await?;
        waits.cancel(&terminal.id, WAITER).await?;
        let delivered = waits
            .register(request(WaitCondition::Key("delivered")))
            .await?;
        waits.cancel(&delivered.id, WAITER).await?;
        let foreign = waits
            .register(WaitRequest {
                waiter: OWNER,
                owner: WAITER,
                ..request(WaitCondition::Key("foreign"))
            })
            .await?;
        let client = pool.get().await?;
        client
            .execute(
                "INSERT INTO machines (id, owner_user_id) VALUES ($1, $2)",
                &[&FOREIGN, &USER],
            )
            .await?;
        client
            .execute(
                "UPDATE sessions SET machine_id = $1 WHERE id = $2",
                &[&FOREIGN, &OWNER],
            )
            .await?;
        client
            .execute(
                "UPDATE coordination_waits SET delivered_at = clock_timestamp() WHERE id = $1",
                &[&delivered.id],
            )
            .await?;

        let mut expected_local = [waiting.id, terminal.id];
        expected_local.sort_unstable();
        let mut local = waits.pending_ids(MACHINE).await?;
        local.sort_unstable();
        assert_eq!(local, expected_local);
        assert_eq!(waits.pending_ids(FOREIGN).await?, [foreign.id]);
        Ok(())
    })
}

#[test]
fn only_local_terminal_wait_can_be_acknowledged_and_only_once() -> Result<()> {
    with_db(async |pool| {
        let waits = CoordinationWaits(pool);
        let wait = waits.register(request(WaitCondition::Key("ack"))).await?;
        assert!(!waits.mark_delivered(&wait.id, MACHINE).await?);
        waits.cancel(&wait.id, WAITER).await?;
        assert!(!waits.mark_delivered(&wait.id, FOREIGN).await?);
        assert!(!waits.mark_delivered("missing-wait", MACHINE).await?);

        let client = pool.get().await?;
        let before: DateTime<Utc> = client
            .query_one("SELECT clock_timestamp()", &[])
            .await?
            .get(0);
        assert!(waits.mark_delivered(&wait.id, MACHINE).await?);
        let after: DateTime<Utc> = client
            .query_one("SELECT clock_timestamp()", &[])
            .await?
            .get(0);
        let first: DateTime<Utc> = client
            .query_one(
                "SELECT delivered_at FROM coordination_waits WHERE id = $1",
                &[&wait.id],
            )
            .await?
            .get(0);
        assert!((before..=after).contains(&first));

        assert!(!waits.mark_delivered(&wait.id, MACHINE).await?);
        let repeated: DateTime<Utc> = client
            .query_one(
                "SELECT delivered_at FROM coordination_waits WHERE id = $1",
                &[&wait.id],
            )
            .await?
            .get(0);
        assert_eq!(repeated, first);
        Ok(())
    })
}

#[test]
fn acknowledgment_rechecks_machine_after_waiting_on_the_waiter() -> Result<()> {
    with_db(async |pool| {
        let waits = CoordinationWaits(pool);
        let wait = waits
            .register(request(WaitCondition::Key("moved-ack")))
            .await?;
        waits.cancel(&wait.id, WAITER).await?;
        let mut mover = pool.get().await?;
        mover
            .execute(
                "INSERT INTO machines (id, owner_user_id) VALUES ($1, $2)",
                &[&FOREIGN, &USER],
            )
            .await?;
        let tx = mover.transaction().await?;
        let mover_backend: i32 = tx.query_one("SELECT pg_backend_pid()", &[]).await?.get(0);
        tx.execute(
            "UPDATE sessions SET machine_id = $1 WHERE id = $2",
            &[&FOREIGN, &WAITER],
        )
        .await?;
        let observer = pool.get().await?;
        let mut acknowledge = std::pin::pin!(waits.mark_delivered(&wait.id, MACHINE));
        let waiter_lock_contended = async {
            loop {
                let blocked: bool = observer
                    .query_one(
                        "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
                         WHERE datname = current_database() AND $1 = ANY(pg_blocking_pids(pid)))",
                        &[&mover_backend],
                    )
                    .await?
                    .get(0);
                if blocked {
                    break Ok::<(), tokio_postgres::Error>(());
                }
            }
        };
        tokio::select! {
            result = &mut acknowledge => panic!("acknowledgment returned while the waiter was locked: {result:?}"),
            blocked = tokio::time::timeout(Duration::from_secs(5), waiter_lock_contended) => blocked??,
        }
        tx.commit().await?;
        assert!(!acknowledge.await?);
        let delivered_at: Option<DateTime<Utc>> = observer
            .query_one(
                "SELECT delivered_at FROM coordination_waits WHERE id = $1",
                &[&wait.id],
            )
            .await?
            .get(0);
        assert_eq!(delivered_at, None);
        Ok(())
    })
}

mod delivery_worker {
    use std::future::{Future, ready};
    use std::num::NonZeroU64;
    use std::sync::Arc;

    use gobby_agents::coordination_wait::worker::{CoordinationDelivery, run};
    use gobby_agents::messaging::{Mailbox, Message, WakeDispatcher, WakeOutcome};
    use gobby_core::domain_error::DomainError;
    use gobby_core::route_family::BoxFut;
    use tokio::sync::{Notify, mpsc};
    use tokio::time::{Instant, timeout};
    use tokio_postgres::{Client, NoTls};

    use super::*;

    const EFFECT_DEADLINE: Duration = Duration::from_secs(10);

    async fn exercise_worker<F, Fut>(
        pool: &Pool,
        wake: F,
        test: impl Future<Output = Result<()>>,
    ) -> Result<()>
    where
        F: FnMut(CoordinationDelivery) -> Fut + Send,
        Fut: Future<Output = bool> + Send,
    {
        tokio::select! {
            () = run(pool, MACHINE, wake) => anyhow::bail!("delivery worker exited early"),
            result = test => result,
        }
    }

    async fn receive<T>(receiver: &mut mpsc::Receiver<T>, witness: &'static str) -> Result<T> {
        timeout(EFFECT_DEADLINE, receiver.recv())
            .await
            .context(witness)?
            .context(witness)
    }

    async fn completed(waits: &CoordinationWaits<'_>, key: &str) -> Result<String> {
        let wait = waits.register(request(WaitCondition::Key(key))).await?;
        Ok(waits.cancel(&wait.id, WAITER).await?.id)
    }

    async fn listener_pid(observer: &Client) -> Result<i32> {
        Ok(observer
            .query_one(
                "SELECT pid FROM pg_stat_activity WHERE datname = current_database()
                   AND query = 'LISTEN \"gobby_coordination_wait\"' AND state = 'idle'",
                &[],
            )
            .await?
            .try_get(0)?)
    }

    #[test]
    fn recovers_then_handles_committed_local_notifications() -> Result<()> {
        with_db(async |pool| {
            let waits = CoordinationWaits(pool);
            let recovered = completed(&waits, "recovered").await?;
            let foreign = waits
                .register(WaitRequest {
                    waiter: OWNER,
                    owner: WAITER,
                    ..request(WaitCondition::Key("other-machine"))
                })
                .await?;
            waits.cancel(&foreign.id, OWNER).await?;
            let client = pool.get().await?;
            client
                .execute(
                    "INSERT INTO machines (id, owner_user_id) VALUES ($1, $2)",
                    &[&FOREIGN, &USER],
                )
                .await?;
            client
                .execute(
                    "UPDATE sessions SET machine_id = $1 WHERE id = $2",
                    &[&FOREIGN, &OWNER],
                )
                .await?;
            let (attempts, mut effects) = mpsc::channel::<CoordinationDelivery>(8);
            exercise_worker(
                pool,
                move |delivery| ready(attempts.try_send(delivery).is_ok()),
                async {
                    let first = receive(
                        &mut effects,
                        "initial recovery did not deliver the local wait",
                    )
                    .await?;
                    assert_eq!(
                        (first.wait.id.as_str(), first.waiter, first.owner),
                        (recovered.as_str(), WAITER, OWNER)
                    );
                    assert_eq!(first.wait.outcome, WaitOutcome::Cancelled);
                    for hint in [&recovered, &foreign.id] {
                        client
                            .query_one("SELECT pg_notify('gobby_coordination_wait', $1)", &[hint])
                            .await?;
                    }
                    let notified = completed(&waits, "after-listen").await?;
                    let second = receive(
                        &mut effects,
                        "committed notification did not deliver the new wait",
                    )
                    .await?;
                    assert_eq!(second.wait.id, notified);
                    assert!(!waits.pending_ids(MACHINE).await?.contains(&recovered));
                    Ok(())
                },
            )
            .await
        })
    }

    /// Python's `rearm_lapsed`: a deadline that ran out while no worker ran is no timeout the
    /// waiter could have seen. Only waits of the worker's own machine get a new one.
    #[test]
    fn a_start_gives_local_waits_that_lapsed_without_a_worker_a_new_deadline() -> Result<()> {
        with_db(async |pool| {
            let waits = CoordinationWaits(pool);
            let local = waits
                .register(request(WaitCondition::Key("lapsed-local")))
                .await?;
            let foreign = waits
                .register(WaitRequest {
                    waiter: OWNER,
                    owner: WAITER,
                    ..request(WaitCondition::Key("lapsed-foreign"))
                })
                .await?;
            let client = pool.get().await?;
            client
                .execute(
                    "INSERT INTO machines (id, owner_user_id) VALUES ($1, $2)",
                    &[&FOREIGN, &USER],
                )
                .await?;
            client
                .execute(
                    "UPDATE sessions SET machine_id = $1 WHERE id = $2",
                    &[&FOREIGN, &OWNER],
                )
                .await?;
            client
                .execute(
                    "UPDATE coordination_waits
                     SET expires_at = clock_timestamp() - interval '5 minutes'",
                    &[],
                )
                .await?;
            let (attempts, mut effects) = mpsc::channel::<CoordinationDelivery>(8);
            exercise_worker(
                pool,
                move |delivery| ready(attempts.try_send(delivery).is_ok()),
                async {
                    let barrier = completed(&waits, "after-start").await?;
                    let first = receive(&mut effects, "the later wait was not delivered").await?;
                    assert_eq!(first.wait.id, barrier, "a lapsed wait timed out at the start");
                    for (id, rearmed) in [(&local.id, true), (&foreign.id, false)] {
                        let row = client
                            .query_one(
                                "SELECT outcome,
                                        expires_at BETWEEN clock_timestamp() + interval '800 seconds'
                                                       AND clock_timestamp() + interval '900 seconds',
                                        expires_at < clock_timestamp() - interval '4 minutes'
                                 FROM coordination_waits WHERE id = $1",
                                &[id],
                            )
                            .await?;
                        assert_eq!(
                            (
                                row.get::<_, &str>(0),
                                row.get::<_, bool>(1),
                                row.get::<_, bool>(2)
                            ),
                            ("waiting", rearmed, !rearmed)
                        );
                    }
                    waits.cancel(&local.id, WAITER).await?;
                    let released =
                        receive(&mut effects, "the re-armed wait was not delivered").await?;
                    assert_eq!(released.wait.id, local.id);
                    assert_eq!(released.wait.outcome, WaitOutcome::Cancelled);
                    Ok(())
                },
            )
            .await
        })
    }

    #[test]
    fn reconnect_recovers_completion_committed_without_a_listener() -> Result<()> {
        with_run_database(async |pool, url| {
            let waits = CoordinationWaits(pool);
            let initial = completed(&waits, "reconnect-gate").await?;
            let (observer, connection) = tokio_postgres::connect(url, NoTls).await?;
            tokio::spawn(connection);
            let gate = Arc::new(Notify::new());
            let release = Arc::clone(&gate);
            let (attempts, mut effects) = mpsc::channel(8);
            let wake = move |delivery: CoordinationDelivery| {
                let gate = Arc::clone(&gate);
                let first = delivery.wait.id == initial;
                let sent = attempts.try_send(delivery).is_ok();
                async move {
                    if first {
                        gate.notified().await;
                    }
                    sent
                }
            };
            exercise_worker(pool, wake, async {
                let first = receive(
                    &mut effects,
                    "initial wake did not reach the reconnect gate",
                )
                .await?;
                assert_eq!(first.wait.outcome, WaitOutcome::Cancelled);
                let before = listener_pid(&observer).await?;
                let terminated: bool = observer
                    .query_one("SELECT pg_terminate_backend($1, 5000)", &[&before])
                    .await?
                    .try_get(0)?;
                assert!(terminated);
                let offline = waits
                    .register(request(WaitCondition::Key("offline")))
                    .await?;

                waits.cancel(&offline.id, WAITER).await?;
                // A reconnect is no start: this deadline ran out under a running worker.
                let lapsed = waits
                    .register(request(WaitCondition::Key("lapsed-offline")))
                    .await?;
                lapse(pool, &lapsed.id).await?;
                release.notify_one();
                let recovered = [
                    receive(&mut effects, "reconnect recovered no completion").await?,
                    receive(&mut effects, "reconnect recovered one completion only").await?,
                ]
                .map(|delivery| (delivery.wait.id, delivery.wait.outcome));
                assert!(
                    recovered.contains(&(offline.id, WaitOutcome::Cancelled))
                        && recovered.contains(&(lapsed.id, WaitOutcome::Timeout)),
                    "{recovered:?}"
                );
                assert_ne!(listener_pid(&observer).await?, before);
                Ok(())
            })
            .await
        })
    }

    async fn lapse(pool: &Pool, wait: &str) -> Result<()> {
        pool.get()
            .await?
            .execute(
                "UPDATE coordination_waits
                 SET expires_at = clock_timestamp() - interval '5 minutes' WHERE id = $1",
                &[&wait],
            )
            .await?;
        Ok(())
    }

    /// Python logs the failure and starts its delivery.
    #[test]
    fn a_start_that_cannot_renew_lapsed_deadlines_still_delivers() -> Result<()> {
        with_db(async |pool| {
            let waits = CoordinationWaits(pool);
            let finished = completed(&waits, "before-start").await?;
            let lapsed = waits
                .register(request(WaitCondition::Key("lapsed")))
                .await?;
            lapse(pool, &lapsed.id).await?;
            pool.get()
                .await?
                .batch_execute(
                    "RESET ROLE;
                     CREATE FUNCTION fixture_refuse_deadline() RETURNS trigger LANGUAGE plpgsql
                       AS $$ BEGIN RAISE EXCEPTION 'fixture refuses the deadline'; END $$;
                     CREATE TRIGGER fixture_refuse_deadline
                       BEFORE UPDATE OF expires_at ON coordination_waits
                       FOR EACH ROW EXECUTE FUNCTION fixture_refuse_deadline();
                     SET ROLE gobby_daemon_runtime",
                )
                .await?;
            let (attempts, mut effects) = mpsc::channel::<CoordinationDelivery>(8);
            exercise_worker(
                pool,
                move |delivery| ready(attempts.try_send(delivery).is_ok()),
                async {
                    let delivered = [
                        receive(&mut effects, "the worker delivered nothing").await?,
                        receive(&mut effects, "the worker delivered one wait only").await?,
                    ]
                    .map(|delivery| (delivery.wait.id, delivery.wait.outcome));
                    assert!(
                        delivered.contains(&(finished, WaitOutcome::Cancelled))
                            && delivered.contains(&(lapsed.id, WaitOutcome::Timeout)),
                        "{delivered:?}"
                    );
                    Ok(())
                },
            )
            .await
        })
    }

    #[test]
    fn waiting_row_delivers_at_its_deadline_without_a_notification() -> Result<()> {
        with_db(async |pool| {
            let waits = CoordinationWaits(pool);
            let wait = waits
                .register(request(WaitCondition::Key("deadline")))
                .await?;
            pool.get().await?.execute(
                "UPDATE coordination_waits SET expires_at = clock_timestamp() + interval '1 second' WHERE id = $1",
                &[&wait.id],
            ).await?;
            let (attempts, mut effects) = mpsc::channel::<CoordinationDelivery>(8);
            exercise_worker(
                pool,
                move |delivery| ready(attempts.try_send(delivery).is_ok()),
                async {
                    let expired = receive(
                        &mut effects,
                        "deadline did not resolve and deliver the waiting row",
                    )
                    .await?;
                    assert_eq!(
                        (expired.wait.id, expired.wait.outcome),
                        (wait.id, WaitOutcome::Timeout)
                    );
                    Ok(())
                },
            )
            .await
        })
    }

    #[test]
    fn unacknowledged_wake_retries_after_five_seconds() -> Result<()> {
        with_db(async |pool| {
            let waits = CoordinationWaits(pool);
            let first_id = completed(&waits, "retry-me").await?;
            let (attempts, mut effects) = mpsc::channel::<(Instant, CoordinationDelivery)>(8);
            let mut accepted = false;
            let wake = move |delivery| {
                let sent = attempts.try_send((Instant::now(), delivery)).is_ok();
                let acknowledged = accepted && sent;
                accepted = true;
                ready(acknowledged)
            };
            exercise_worker(pool, wake, async {
                let (first_at, first) =
                    receive(&mut effects, "first protected wake was not attempted").await?;
                assert_eq!(first.wait.id, first_id);
                assert!(waits.pending_ids(MACHINE).await?.contains(&first_id));
                let (retry_at, retry) =
                    receive(&mut effects, "undelivered wake did not retry").await?;
                assert_eq!(retry.wait.id, first_id);
                assert!(retry_at.duration_since(first_at) >= Duration::from_secs(5));
                let barrier = completed(&waits, "after-retry").await?;
                let (_, later) =
                    receive(&mut effects, "worker did not continue after the retry").await?;
                assert_eq!(later.wait.id, barrier);
                assert!(!waits.pending_ids(MACHINE).await?.contains(&first_id));
                Ok(())
            })
            .await
        })
    }

    struct RecordingDispatcher {
        woken: mpsc::Sender<Message>,
        fail: bool,
    }

    impl WakeDispatcher for RecordingDispatcher {
        fn dispatch<'a>(
            &'a self,
            messages: &'a [Message],
        ) -> BoxFut<'a, Result<Vec<WakeOutcome>, DomainError>> {
            Box::pin(async move {
                for message in messages {
                    let _ = self.woken.try_send(message.clone());
                }
                if self.fail {
                    return Err(DomainError::internal(std::io::Error::other(
                        "live wake fixture failure",
                    )));
                }
                Ok(messages
                    .iter()
                    .map(|message| WakeOutcome {
                        message_id: message.id,
                        session_id: message.to_session,
                        delivered: true,
                        details: Value::Null,
                    })
                    .collect())
            })
        }
    }

    fn mailbox_pool(url: &str, acquire_timeout: Duration) -> Result<Arc<Pool>> {
        Ok(Arc::new(Pool::build(
            url,
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-coordination-mailbox-test".into(),
                acquire_timeout,
            },
        )?))
    }

    fn recording_mailbox(pool: Arc<Pool>, fail: bool) -> (Mailbox, mpsc::Receiver<Message>) {
        let (woken, receiver) = mpsc::channel(8);
        (
            Mailbox::new(pool, Arc::new(RecordingDispatcher { woken, fail })),
            receiver,
        )
    }

    async fn exercise_mailbox(
        pool: &Pool,
        mailbox: &Mailbox,
        attempts: mpsc::Sender<String>,
        test: impl Future<Output = Result<()>>,
    ) -> Result<()> {
        let wake = move |delivery: CoordinationDelivery| {
            let _ = attempts.try_send(delivery.wait.id.clone());
            delivery.deliver(mailbox, MACHINE)
        };
        exercise_worker(pool, wake, test).await
    }

    async fn notices(pool: &Pool, wait_id: &str) -> Result<i64> {
        Ok(pool
            .get()
            .await?
            .query_one(
                "SELECT count(*) FROM inter_session_messages
                 WHERE to_session = $1 AND message_type = 'completion_notification'
                   AND metadata_json->>'wait_id' = $2",
                &[&WAITER, &wait_id],
            )
            .await?
            .try_get(0)?)
    }

    async fn terminal_delivery(
        waits: &CoordinationWaits<'_>,
        key: &str,
    ) -> Result<CoordinationDelivery> {
        let registered = waits.register(request(WaitCondition::Key(key))).await?;
        Ok(CoordinationDelivery {
            waiter: WAITER,
            owner: OWNER,
            wait: waits.cancel(&registered.id, WAITER).await?,
        })
    }

    fn notice_wait_id(notice: &Message) -> Option<&str> {
        notice.metadata.as_ref()?.get("wait_id")?.as_str()
    }

    #[test]
    fn mailbox_delivery_wakes_the_waiter_then_acknowledges() -> Result<()> {
        with_run_database(async |pool, url| {
            let waits = CoordinationWaits(pool);
            let wait_id = completed(&waits, "mailbox-delivery").await?;
            let (mailbox, mut woken) =
                recording_mailbox(mailbox_pool(url, Duration::from_secs(5))?, false);
            let (attempts, mut attempted) = mpsc::channel(8);
            exercise_mailbox(pool, &mailbox, attempts, async {
                let first =
                    receive(&mut attempted, "worker did not attempt mailbox delivery").await?;
                assert_eq!(first, wait_id);
                let notice =
                    receive(&mut woken, "mailbox delivery did not wake the waiter").await?;
                assert_eq!(
                    (notice.to_session, notice.message_type.as_str()),
                    (WAITER, "completion_notification")
                );
                assert_eq!(notice_wait_id(&notice), Some(wait_id.as_str()));
                let barrier = completed(&waits, "after-mailbox-delivery").await?;
                let next =
                    receive(&mut attempted, "worker did not continue after delivery").await?;
                assert_eq!(next, barrier);
                assert!(!waits.pending_ids(MACHINE).await?.contains(&wait_id));
                assert_eq!(notices(pool, &wait_id).await?, 1);
                Ok(())
            })
            .await
        })
    }

    #[test]
    fn live_wake_failure_after_the_notice_commits_still_acknowledges() -> Result<()> {
        with_run_database(async |pool, url| {
            let waits = CoordinationWaits(pool);
            let wait_id = completed(&waits, "failed-live-wake").await?;
            let (mailbox, mut woken) =
                recording_mailbox(mailbox_pool(url, Duration::from_secs(5))?, true);
            let (attempts, mut attempted) = mpsc::channel(8);
            exercise_mailbox(pool, &mailbox, attempts, async {
                let first =
                    receive(&mut attempted, "worker did not attempt mailbox delivery").await?;
                assert_eq!(first, wait_id);
                let notice = receive(
                    &mut woken,
                    "committed notice was not offered to the live wake",
                )
                .await?;
                assert_eq!(notice_wait_id(&notice), Some(wait_id.as_str()));
                let barrier = completed(&waits, "after-failed-live-wake").await?;
                let next =
                    receive(&mut attempted, "worker did not continue after delivery").await?;
                assert_eq!(next, barrier);
                assert!(!waits.pending_ids(MACHINE).await?.contains(&wait_id));
                assert_eq!(notices(pool, &wait_id).await?, 1);
                Ok(())
            })
            .await
        })
    }

    #[test]
    fn already_read_notice_acknowledges_without_another_wake() -> Result<()> {
        with_run_database(async |pool, url| {
            let waits = CoordinationWaits(pool);
            let wait_id = completed(&waits, "already-read").await?;
            let (mailbox, mut woken) =
                recording_mailbox(mailbox_pool(url, Duration::from_secs(5))?, false);
            let read = mailbox
                .write_coordination_completion(&wait_id, WAITER, MACHINE)
                .await?
                .context("fixture notice was not written")?;
            pool.get()
                .await?
                .execute(
                    "UPDATE inter_session_messages SET delivered_at = clock_timestamp() WHERE id = $1",
                    &[&read],
                )
                .await?;
            let (attempts, mut attempted) = mpsc::channel(8);
            exercise_mailbox(pool, &mailbox, attempts, async {
                let first =
                    receive(&mut attempted, "worker did not attempt mailbox delivery").await?;
                assert_eq!(first, wait_id);
                let barrier = completed(&waits, "after-already-read").await?;
                let next =
                    receive(&mut attempted, "worker did not continue after delivery").await?;
                assert_eq!(next, barrier);
                assert!(!waits.pending_ids(MACHINE).await?.contains(&wait_id));
                assert_eq!(notices(pool, &wait_id).await?, 1);
                let notice = receive(&mut woken, "the next unread notice was not woken").await?;
                assert_eq!(notice_wait_id(&notice), Some(barrier.as_str()));
                Ok(())
            })
            .await
        })
    }

    #[test]
    fn refused_binding_or_mailbox_error_leaves_the_wait_pending() -> Result<()> {
        with_run_database(async |pool, url| {
            let waits = CoordinationWaits(pool);
            let refused = terminal_delivery(&waits, "refused-binding").await?;
            let failed = terminal_delivery(&waits, "mailbox-error").await?;
            let (refused_id, failed_id) = (refused.wait.id.clone(), failed.wait.id.clone());
            let (mailbox, mut woken) =
                recording_mailbox(mailbox_pool(url, Duration::from_secs(5))?, false);
            assert!(!refused.deliver(&mailbox, FOREIGN).await);

            // Only the refused delivery gets the short limit: connecting may take longer on a busy host.
            let exhausted = mailbox_pool(url, Duration::from_secs(5))?;
            let held = (exhausted.get().await?, exhausted.get().await?);
            exhausted.set_acquire_timeout_ms(NonZeroU64::new(200).expect("not zero"));
            let (unavailable, _) = recording_mailbox(Arc::clone(&exhausted), false);
            assert!(!failed.deliver(&unavailable, MACHINE).await);
            drop(held);
            let (refused, failed) = (refused_id, failed_id);

            let pending = waits.pending_ids(MACHINE).await?;
            for id in [&refused, &failed] {
                assert!(pending.contains(id));
                assert_eq!(notices(pool, id).await?, 0);
            }
            assert!(woken.try_recv().is_err());
            Ok(())
        })
    }
}
