//! The write fence on the isolated test hub: each case runs in its own scratch schema holding a
//! `deployment_runtime` row and a scratch table the runtime role may write.

use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use tokio_postgres::NoTls;

use super::*;
use crate::postgres_pool::{DedicatedSession, PoolSettings, TransactionError};
use crate::write_fence::{StaleAuthority, WriteFence};

#[path = "fence_tests/lost_mark.rs"]
mod lost_mark;

/// Always `Some`: a missing or refused hub panics.
fn database_url() -> Option<String> {
    Some(
        gobby_test_support::hub_guard::database_url_for_tests()
            .unwrap_or_else(|error| panic!("{error}")),
    )
}

/// One scratch schema, its admin session, its pool URL, and a token (so a fence key) no other
/// case shares: the advisory locks are database-wide.
struct Scratch {
    admin: tokio_postgres::Client,
    schema: String,
    pool_url: String,
    token: String,
}

impl Scratch {
    async fn open(url: &str, with_runtime_row: bool) -> Result<Self> {
        let (admin, connection) = tokio_postgres::connect(url, NoTls).await?;
        tokio::spawn(connection);
        let unique = uuid::Uuid::new_v4().simple().to_string();
        let token = unique[..16].to_owned();
        let schema = format!("test_rust_fence_{unique}");
        admin
            .batch_execute(&format!(
                "CREATE SCHEMA {schema}; GRANT USAGE ON SCHEMA {schema} TO gobby_daemon_runtime; \
                 CREATE TABLE {schema}.writes (id text PRIMARY KEY); \
                 GRANT SELECT, INSERT ON {schema}.writes TO gobby_daemon_runtime"
            ))
            .await?;
        if with_runtime_row {
            admin
                .batch_execute(&format!(
                    "CREATE TABLE {schema}.deployment_runtime (deployment_token text PRIMARY KEY, \
                     fencing_epoch bigint NOT NULL); \
                     GRANT SELECT ON {schema}.deployment_runtime TO gobby_daemon_runtime; \
                     INSERT INTO {schema}.deployment_runtime VALUES ('{token}', 1)"
                ))
                .await?;
        }
        let separator = if url.contains('?') { '&' } else { '?' };
        Ok(Self {
            admin,
            pool_url: format!("{url}{separator}options=-csearch_path%3D{schema}"),
            schema,
            token,
        })
    }

    fn fence(&self, epoch: i64) -> WriteFence {
        WriteFence::new(&self.token, epoch)
    }

    fn pool(&self) -> Result<Pool> {
        Ok(Pool::build(
            &self.pool_url,
            PoolSettings {
                max_size: 2,
                application_name: format!("gobby-gdaemon-fence-{}", uuid::Uuid::new_v4().simple()),
                acquire_timeout: Duration::from_secs(5),
            },
        )?)
    }

    async fn rotate(&self, epoch: i64) -> Result<()> {
        self.admin
            .execute(
                &format!(
                    "UPDATE {}.deployment_runtime SET fencing_epoch = $1 WHERE deployment_token = $2",
                    self.schema
                ),
                &[&epoch, &self.token],
            )
            .await?;
        Ok(())
    }

    async fn written(&self) -> Result<Vec<String>> {
        Ok(self
            .admin
            .query(
                &format!("SELECT id FROM {}.writes ORDER BY id", self.schema),
                &[],
            )
            .await?
            .iter()
            .map(|row| row.get(0))
            .collect())
    }

    /// The backends holding the fence key, with their lock mode.
    async fn fence_holders(&self) -> Result<Vec<(i32, String)>> {
        let key = self.fence(0).key();
        Ok(self
            .admin
            .query(
                "SELECT pid, mode FROM pg_locks WHERE locktype = 'advisory' AND granted \
                 AND objsubid = 1 AND ((classid::bigint << 32) | objid::bigint) = $1 \
                 AND database = (SELECT oid FROM pg_database WHERE datname = current_database())",
                &[&key],
            )
            .await?
            .iter()
            .map(|row| (row.get(0), row.get(1)))
            .collect())
    }

    async fn close(self) -> Result<()> {
        self.admin
            .batch_execute(&format!("DROP SCHEMA {} CASCADE", self.schema))
            .await?;
        Ok(())
    }
}

async fn insert(pool: &Pool, id: &str) -> Result<(), TransactionError> {
    pool.transaction(None, async |txn| {
        txn.execute("INSERT INTO writes (id) VALUES ($1)", &[&id])
            .await
    })
    .await
    .map(drop)
}

async fn insert_fenced(pool: &Pool, id: &str) -> Result<(), TransactionError> {
    pool.fenced_transaction(None, async |txn| {
        txn.execute("INSERT INTO writes (id) VALUES ($1)", &[&id])
            .await
    })
    .await
    .map(drop)
}

fn stale(outcome: Result<(), TransactionError>) -> Option<StaleAuthority> {
    match outcome {
        Err(TransactionError::Stale(stale)) => Some(stale),
        _ => None,
    }
}

#[tokio::test]
async fn savepoint_statement_failure_allows_fenced_sibling_commit() -> Result<()> {
    let Some(url) = database_url() else {
        return Ok(());
    };
    let scratch = Scratch::open(&url, true).await?;
    let pool = scratch.pool()?.with_fence(scratch.fence(1));
    insert(&pool, "existing").await?;

    let outcome = pool
        .transaction_with_savepoints(None, async |txn| {
            let duplicate = txn
                .with_savepoint(async |child| {
                    child
                        .execute(
                            "INSERT INTO writes (id) VALUES ('child-before-failure')",
                            &[],
                        )
                        .await?;
                    child
                        .execute("INSERT INTO writes (id) VALUES ('existing')", &[])
                        .await
                })
                .await?;
            assert!(matches!(duplicate, Err(TransactionError::Server(error))
                if error.code() == Some(&tokio_postgres::error::SqlState::UNIQUE_VIOLATION)));
            let holders = scratch
                .fence_holders()
                .await
                .map_err(|_| TransactionError::Aborted)?;
            assert_eq!(
                holders.len(),
                1,
                "child rollback must retain the outer fence"
            );
            txn.execute("INSERT INTO writes (id) VALUES ('sibling')", &[])
                .await?;
            Ok::<_, TransactionError>(())
        })
        .await;
    let written = scratch.written().await?;
    scratch.close().await?;

    assert!(
        outcome.is_ok(),
        "child rollback must allow sibling commit: {outcome:?}"
    );
    assert_eq!(written, ["existing", "sibling"]);
    Ok(())
}

#[tokio::test]
async fn stale_outer_fence_refuses_savepoint_body_and_siblings() -> Result<()> {
    let Some(url) = database_url() else {
        return Ok(());
    };
    let scratch = Scratch::open(&url, true).await?;
    let pool = scratch.pool()?.with_fence(scratch.fence(1));
    insert(&pool, "existing").await?;
    scratch.rotate(2).await?;
    let mut entered = false;

    let outcome = pool
        .transaction_with_savepoints(None, async |txn| {
            entered = true;
            txn.with_savepoint(async |child| {
                child
                    .execute("INSERT INTO writes (id) VALUES ('child')", &[])
                    .await
            })
            .await??;
            txn.execute("INSERT INTO writes (id) VALUES ('sibling')", &[])
                .await?;
            Ok(())
        })
        .await;
    let written = scratch.written().await?;
    scratch.close().await?;

    assert_eq!(stale(outcome), Some(ROTATED));
    assert!(
        !entered,
        "stale authority must refuse before the outer callback"
    );
    assert_eq!(written, ["existing"]);
    Ok(())
}

#[tokio::test]
async fn armed_transaction_refuses_a_rotated_epoch() -> Result<()> {
    let Some(url) = database_url() else {
        return Ok(());
    };
    let scratch = Scratch::open(&url, true).await?;
    let pool = scratch.pool()?.with_fence(scratch.fence(1));

    insert(&pool, "under-epoch-1").await?;
    scratch.rotate(2).await?;
    let refused = insert(&pool, "after-rotation").await;

    assert_eq!(
        stale(refused),
        Some(StaleAuthority {
            expected: Some(1),
            found: Some(2)
        }),
        "a transaction bound to epoch 1 refuses once the hub holds 2"
    );
    assert_eq!(scratch.written().await?, vec!["under-epoch-1".to_owned()]);
    scratch.close().await
}

#[tokio::test]
async fn armed_transaction_refuses_a_missing_row() -> Result<()> {
    let Some(url) = database_url() else {
        return Ok(());
    };
    let scratch = Scratch::open(&url, true).await?;
    let pool = scratch
        .pool()?
        .with_fence(WriteFence::new("0000000000000000", 1));

    let refused = insert(&pool, "no-row").await;

    assert_eq!(
        stale(refused),
        Some(StaleAuthority {
            expected: Some(1),
            found: None
        })
    );
    assert!(scratch.written().await?.is_empty());
    scratch.close().await
}

#[tokio::test]
async fn armed_transaction_holds_the_shared_fence_until_it_ends() -> Result<()> {
    let Some(url) = database_url() else {
        return Ok(());
    };
    let scratch = Scratch::open(&url, true).await?;
    let pool = scratch.pool()?.with_fence(scratch.fence(1));

    let (inside, pid) = pool
        .transaction(None, async |txn| {
            let pid: i32 = txn.query_one("SELECT pg_backend_pid()", &[]).await?.get(0);
            let holders = scratch
                .fence_holders()
                .await
                .map_err(|_| TransactionError::Aborted)?;
            Ok::<_, TransactionError>((holders, pid))
        })
        .await?;

    assert_eq!(
        inside,
        vec![(pid, "ShareLock".to_owned())],
        "the transaction holds the fence shared while it runs"
    );
    assert!(
        scratch.fence_holders().await?.is_empty(),
        "COMMIT releases it"
    );
    scratch.close().await
}

/// A dormant pool sends no extra statement: no fence lock is taken, and the epoch table need
/// not exist.
#[tokio::test]
async fn dormant_pool_sends_no_extra_statement() -> Result<()> {
    let Some(url) = database_url() else {
        return Ok(());
    };
    let scratch = Scratch::open(&url, false).await?;
    let pool = scratch.pool()?;

    let holders = pool
        .transaction(None, async |txn| {
            txn.execute("INSERT INTO writes (id) VALUES ('dormant')", &[])
                .await?;
            scratch
                .fence_holders()
                .await
                .map_err(|_| TransactionError::Aborted)
        })
        .await?;

    assert!(holders.is_empty(), "no fence lock: {holders:?}");
    assert_eq!(scratch.written().await?, vec!["dormant".to_owned()]);
    scratch.close().await
}

#[tokio::test]
async fn revoked_pool_refuses_before_its_checkout() -> Result<()> {
    let Some(url) = database_url() else {
        return Ok(());
    };
    let scratch = Scratch::open(&url, true).await?;
    let pool = scratch.pool()?.with_fence(scratch.fence(1));
    pool.revoke_fence();

    let refused = insert(&pool, "revoked").await;

    assert_eq!(stale(refused), Some(StaleAuthority::revoked()));
    assert_eq!(pool.status().size, 0, "no connection was opened");
    scratch.close().await
}

/// Work admitted under one lifetime keeps its epoch across a rebind of its pool.
#[tokio::test]
async fn captured_binding_survives_a_rebind() -> Result<()> {
    let Some(url) = database_url() else {
        return Ok(());
    };
    let scratch = Scratch::open(&url, true).await?;
    let pool = scratch.pool()?.with_fence(scratch.fence(1));
    let admitted = pool.capture_fence();
    pool.rebind_fence(scratch.fence(1));
    assert!(admitted.is_current_for(&pool), "the same fence, bound anew");

    scratch.rotate(2).await?;
    pool.rebind_fence(scratch.fence(2));
    assert!(!admitted.is_current_for(&pool), "bound to a later epoch");
    let old = admitted.clone().scope(insert(&pool, "old-request")).await;
    let new = insert(&pool, "new-request").await;
    pool.rebind_fence(scratch.fence(1));
    pool.revoke_fence();
    assert!(!admitted.is_current_for(&pool), "revoked");
    assert!(
        !pool.capture_fence().is_current_for(&pool),
        "a capture of a revoked binding is never current"
    );

    assert_eq!(
        stale(old),
        Some(StaleAuthority {
            expected: Some(1),
            found: Some(2)
        }),
        "the request admitted under epoch 1 keeps it"
    );
    assert!(
        new.is_ok(),
        "new work runs under the rebound epoch: {new:?}"
    );
    assert_eq!(scratch.written().await?, vec!["new-request".to_owned()]);
    scratch.close().await
}

/// A task a request spawns through `carry` keeps the request's binding across a rebind; one
/// spawned without it runs under the pool's current binding.
#[tokio::test]
async fn carried_spawn_keeps_the_request_binding() -> Result<()> {
    let Some(url) = database_url() else {
        return Ok(());
    };
    let scratch = Scratch::open(&url, true).await?;
    let pool = std::sync::Arc::new(scratch.pool()?.with_fence(scratch.fence(1)));
    let admitted = pool.capture_fence();

    scratch.rotate(2).await?;
    pool.rebind_fence(scratch.fence(2));
    let (carried, bare) = admitted
        .scope(async {
            let carried = tokio::spawn(FenceCapture::carry({
                let pool = std::sync::Arc::clone(&pool);
                async move { insert(&pool, "carried").await }
            }));
            let bare = tokio::spawn({
                let pool = std::sync::Arc::clone(&pool);
                async move { insert(&pool, "bare").await }
            });
            (carried.await, bare.await)
        })
        .await;

    assert_eq!(
        stale(carried?),
        Some(StaleAuthority {
            expected: Some(1),
            found: Some(2)
        }),
        "the carried task keeps the request's epoch 1"
    );
    let bare = bare?;
    assert!(
        bare.is_ok(),
        "an uncarried task runs under epoch 2: {bare:?}"
    );
    assert_eq!(scratch.written().await?, vec!["bare".to_owned()]);
    scratch.close().await
}

/// A transaction whose lock waits behind an exclusive holder reads the epoch the holder
/// committed: the read is a separate statement, with a snapshot taken after the grant.
#[tokio::test]
async fn epoch_read_follows_the_lock_grant() -> Result<()> {
    let Some(url) = database_url() else {
        return Ok(());
    };
    let outcome = queued_write(&url, "gobby-gdaemon-fence-queued", "").await?;
    assert_eq!(outcome, (Some(ROTATED), Vec::new()));
    Ok(())
}

/// The fence sets READ COMMITTED itself: under a connection default of REPEATABLE READ the
/// epoch read would reuse the snapshot the lock wait began with, and the write would commit.
#[tokio::test]
async fn epoch_read_follows_the_lock_grant_under_a_repeatable_read_default() -> Result<()> {
    let Some(url) = database_url() else {
        return Ok(());
    };
    let outcome = queued_write(
        &url,
        "gobby-gdaemon-fence-queued-rr",
        "%20-cdefault_transaction_isolation%3Drepeatable%5C%20read",
    )
    .await?;
    assert_eq!(outcome, (Some(ROTATED), Vec::new()));
    Ok(())
}

/// The refusal of a write bound to epoch 1 that saw the rotation to epoch 2.
const ROTATED: StaleAuthority = StaleAuthority {
    expected: Some(1),
    found: Some(2),
};

/// Queues one armed write behind an exclusive holder that rotates the epoch, on a pool whose
/// connections add `options` to their startup options. Returns the write's refusal and the
/// rows written.
async fn queued_write(
    url: &str,
    name: &'static str,
    options: &str,
) -> Result<(Option<StaleAuthority>, Vec<String>)> {
    let scratch = Scratch::open(url, true).await?;
    let (barrier, connection) = tokio_postgres::connect(url, NoTls).await?;
    tokio::spawn(connection);
    let key = scratch.fence(0).key();
    barrier.batch_execute("BEGIN").await?;
    barrier
        .query_one("SELECT pg_advisory_xact_lock($1)", &[&key])
        .await?;

    let queued = tokio::spawn({
        let pool_url = format!("{}{options}", scratch.pool_url);
        let fence = scratch.fence(1);
        async move {
            let pool = Pool::build(
                &pool_url,
                PoolSettings {
                    max_size: 2,
                    application_name: name.to_owned(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )
            .expect("pool builds")
            .with_fence(fence);
            insert(&pool, "queued").await
        }
    });
    wait_for_lock_wait(&scratch.admin, name).await?;
    barrier
        .execute(
            &format!(
                "UPDATE {}.deployment_runtime SET fencing_epoch = 2",
                scratch.schema
            ),
            &[],
        )
        .await?;
    barrier.batch_execute("COMMIT").await?;
    let outcome = (stale(queued.await?), scratch.written().await?);
    scratch.close().await?;
    Ok(outcome)
}

/// Waits until the backend named `name` is blocked on an advisory lock.
async fn wait_for_lock_wait(admin: &tokio_postgres::Client, name: &str) -> Result<()> {
    let until = Instant::now() + Duration::from_secs(5);
    while Instant::now() < until {
        let waiting: bool = admin
            .query_one(
                "SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE application_name = $1 \
                 AND wait_event_type = 'Lock' AND wait_event = 'advisory')",
                &[&name],
            )
            .await?
            .get(0);
        if waiting {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    anyhow::bail!("{name} never waited on the fence")
}

#[test]
fn stale_authority_is_not_a_pool_outage() {
    let error = TransactionError::from(StaleAuthority::revoked());
    assert!(matches!(error, TransactionError::Stale(_)));
    assert!(
        !matches!(error, TransactionError::Pool(_)),
        "stale authority never reads as an unavailable pool"
    );
}

#[tokio::test]
async fn read_snapshot_reports_database_mode() -> Result<()> {
    let Some(url) = database_url() else {
        return Ok(());
    };
    let scratch = Scratch::open(&url, true).await?;
    let pool = scratch.pool()?.with_fence(scratch.fence(1));
    let snapshot: Result<(String, String), TransactionError> = pool
        .read_snapshot(async |txn| {
            let row = txn
                .query_one(
                    "SELECT current_setting('transaction_read_only'), \
                     current_setting('transaction_isolation')",
                    &[],
                )
                .await?;
            Ok((row.get(0), row.get(1)))
        })
        .await;
    scratch.close().await?;
    assert!(snapshot.is_ok(), "snapshot did not open: {snapshot:?}");
    assert_eq!(
        snapshot.unwrap(),
        ("on".to_owned(), "repeatable read".to_owned())
    );
    Ok(())
}

#[tokio::test]
async fn read_snapshot_keeps_stable_view_across_committed_write() -> Result<()> {
    let Some(url) = database_url() else {
        return Ok(());
    };
    let scratch = Scratch::open(&url, true).await?;
    let reader = scratch.pool()?.with_fence(scratch.fence(1));
    let writer = scratch.pool()?.with_fence(scratch.fence(1));
    insert(&writer, "first").await?;
    let snapshot: Result<(Vec<String>, Vec<String>), TransactionError> = reader
        .read_snapshot(async |txn| {
            let before = txn
                .query("SELECT id FROM writes ORDER BY id", &[])
                .await?
                .iter()
                .map(|row| row.get(0))
                .collect();
            insert(&writer, "later").await?;
            let after = txn
                .query("SELECT id FROM writes ORDER BY id", &[])
                .await?
                .iter()
                .map(|row| row.get(0))
                .collect();
            Ok((before, after))
        })
        .await;
    let committed = scratch.written().await?;
    scratch.close().await?;
    assert!(snapshot.is_ok(), "snapshot did not open: {snapshot:?}");
    let (before, after) = snapshot.unwrap();
    assert_eq!(before, ["first"]);
    assert_eq!(after, before);
    assert_eq!(committed, ["first", "later"]);
    Ok(())
}

#[tokio::test]
async fn read_snapshot_database_refuses_writes() -> Result<()> {
    use tokio_postgres::error::SqlState;

    let Some(url) = database_url() else {
        return Ok(());
    };
    let scratch = Scratch::open(&url, false).await?;
    let pool = scratch.pool()?;
    let refused: Result<(), TransactionError> = pool
        .read_snapshot(async |txn| {
            txn.execute("INSERT INTO writes (id) VALUES ($1)", &[&"fixture"])
                .await
                .map(drop)
        })
        .await;
    let committed = scratch.written().await?;
    scratch.close().await?;
    assert!(matches!(
        refused,
        Err(TransactionError::Server(error))
            if error.code() == Some(&SqlState::READ_ONLY_SQL_TRANSACTION)
    ));
    assert!(committed.is_empty());
    Ok(())
}

#[tokio::test]
async fn read_snapshot_rejects_after_commit_registration() -> Result<()> {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let Some(url) = database_url() else {
        return Ok(());
    };
    let scratch = Scratch::open(&url, true).await?;
    let pool = scratch.pool()?.with_fence(scratch.fence(1));
    let called = Arc::new(AtomicBool::new(false));
    let marker = Arc::clone(&called);
    let refused: Result<(), TransactionError> = pool
        .read_snapshot(async move |txn| {
            txn.after_commit(Box::new(move || {
                marker.store(true, Ordering::SeqCst);
                Ok(())
            }));
            Ok(())
        })
        .await;
    scratch.close().await?;
    assert!(matches!(
        refused,
        Err(TransactionError::SnapshotCallbackRegistered)
    ));
    assert!(!called.load(Ordering::SeqCst));
    Ok(())
}

#[tokio::test]
async fn read_snapshot_revoked_pool_refuses_before_checkout() -> Result<()> {
    use std::sync::atomic::{AtomicBool, Ordering};

    let Some(url) = database_url() else {
        return Ok(());
    };
    let scratch = Scratch::open(&url, true).await?;
    let pool = scratch.pool()?.with_fence(scratch.fence(1));
    pool.revoke_fence();
    let called = AtomicBool::new(false);
    let refused: Result<(), TransactionError> = pool
        .read_snapshot(async |_| {
            called.store(true, Ordering::SeqCst);
            Ok(())
        })
        .await;
    let connections = pool.status().size;
    scratch.close().await?;
    assert_eq!(stale(refused), Some(StaleAuthority::revoked()));
    assert!(!called.load(Ordering::SeqCst));
    assert_eq!(connections, 0, "no connection was opened");
    Ok(())
}

#[tokio::test]
async fn fenced_transaction_refuses_an_unarmed_pool_before_its_checkout() -> Result<()> {
    let Some(url) = database_url() else {
        return Ok(());
    };
    let scratch = Scratch::open(&url, true).await?;
    let pool = scratch.pool()?;

    let refused = insert_fenced(&pool, "unarmed").await;

    let connections = pool.status().size;
    let written = scratch.written().await?;
    scratch.close().await?;
    assert!(
        matches!(refused, Err(TransactionError::Unfenced)),
        "an unarmed pool is refused: {refused:?}"
    );
    assert_eq!(connections, 0, "no connection was opened");
    assert!(written.is_empty(), "nothing was written: {written:?}");
    Ok(())
}

#[tokio::test]
async fn fenced_transaction_bounded_refuses_an_unarmed_pool_before_its_checkout() -> Result<()> {
    let url = database_url().context("requires isolated test hub")?;
    let scratch = Scratch::open(&url, true).await?;
    let pool = scratch.pool()?;
    let deadline = tokio::time::Instant::now() + BOUNDED;

    let refused = pool
        .fenced_transaction_bounded(deadline, None, async |txn| {
            txn.execute("INSERT INTO writes (id) VALUES ('unarmed')", &[])
                .await
        })
        .await;

    let connections = pool.status().size;
    let written = scratch.written().await?;
    scratch.close().await?;
    assert!(
        matches!(refused, Err(TransactionError::Unfenced)),
        "an unarmed pool is refused: {refused:?}"
    );
    assert_eq!(connections, 0, "no connection was opened");
    assert!(written.is_empty(), "nothing was written: {written:?}");
    Ok(())
}

/// The body spends 1.5 of its 2 s on the server, then waits for a lock nobody releases: the
/// wait gets the 0.5 s left, not a fresh limit.
#[tokio::test]
async fn fenced_transaction_bounded_ends_a_later_wait_at_the_same_deadline() -> Result<()> {
    let url = database_url().context("requires isolated test hub")?;
    let scratch = Scratch::open(&url, true).await?;
    let pool = named_pool(&scratch, "gobby-gdaemon-fence-body-deadline")?;
    let (holder, connection) = tokio_postgres::connect(&scratch.pool_url, NoTls).await?;
    tokio::spawn(connection);
    let key = i64::from_str_radix(&scratch.token[..15], 16)?;
    holder.batch_execute("BEGIN").await?;
    holder
        .query_one("SELECT pg_advisory_xact_lock($1)", &[&key])
        .await?;

    let mut waited = None;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    let outcome = tokio::time::timeout(
        Duration::from_secs(10),
        pool.fenced_transaction_bounded(deadline, None, async |txn| {
            txn.execute("INSERT INTO writes (id) VALUES ('late')", &[])
                .await?;
            txn.execute("SELECT pg_sleep(1.5)", &[]).await?;
            let started = Instant::now();
            let ended = txn
                .execute("SELECT pg_advisory_xact_lock($1)", &[&key])
                .await;
            waited = Some(started.elapsed());
            ended
        }),
    )
    .await;
    holder.batch_execute("ROLLBACK").await?;
    let written = scratch.written().await?;
    scratch.close().await?;

    let refused = match &outcome {
        Ok(Err(TransactionError::Server(error))) => error
            .code()
            .is_some_and(|code| ["55P03", "57014"].contains(&code.code())),
        Ok(Err(TransactionError::DeadlinePassed)) => true,
        _ => false,
    };
    assert!(refused, "{outcome:?}");
    assert!(
        waited.is_none_or(|waited| waited < Duration::from_millis(1_500)),
        "{waited:?}"
    );
    assert!(written.is_empty(), "{written:?}");
    Ok(())
}

/// A request admitted before its pool was armed stays unfenced, whatever the pool holds now.
#[tokio::test]
async fn fenced_transaction_refuses_a_captured_unarmed_binding() -> Result<()> {
    let Some(url) = database_url() else {
        return Ok(());
    };
    let scratch = Scratch::open(&url, true).await?;
    let pool = scratch.pool()?;
    let admitted = pool.capture_fence();
    pool.rebind_fence(scratch.fence(1));

    let old = admitted.scope(insert_fenced(&pool, "old-request")).await;
    let new = insert_fenced(&pool, "new-request").await;

    let written = scratch.written().await?;
    scratch.close().await?;
    assert!(
        matches!(old, Err(TransactionError::Unfenced)),
        "the request keeps its unarmed binding: {old:?}"
    );
    assert!(new.is_ok(), "new work runs under the armed pool: {new:?}");
    assert_eq!(written, vec!["new-request".to_owned()]);
    Ok(())
}

#[tokio::test]
async fn fenced_transaction_commits_when_armed_and_reports_revoked_authority() -> Result<()> {
    let Some(url) = database_url() else {
        return Ok(());
    };
    let scratch = Scratch::open(&url, true).await?;
    let pool = scratch.pool()?.with_fence(scratch.fence(1));

    let armed = insert_fenced(&pool, "armed").await;
    pool.revoke_fence();
    let revoked = insert_fenced(&pool, "revoked").await;

    let written = scratch.written().await?;
    scratch.close().await?;
    assert!(armed.is_ok(), "an armed pool commits: {armed:?}");
    assert_eq!(stale(revoked), Some(StaleAuthority::revoked()));
    assert_eq!(written, vec!["armed".to_owned()]);
    Ok(())
}

#[tokio::test]
async fn external_authority_checks_the_held_transaction_without_a_checkout_or_lock() -> Result<()> {
    let Some(url) = database_url() else {
        return Ok(());
    };
    let scratch = Scratch::open(&url, true).await?;
    let pool = scratch.pool()?;
    let mut client = pool.get().await?;
    let other = pool.get().await?;
    let tx = client.transaction().await?;
    assert!(matches!(
        pool.check_external_authority(&tx).await,
        Err(TransactionError::Unfenced)
    ));
    pool.rebind_fence(scratch.fence(1));
    let first = pool.capture_fence();
    first
        .clone()
        .scope(pool.check_external_authority(&tx))
        .await?;
    assert!(scratch.fence_holders().await?.is_empty());
    scratch
        .admin
        .execute(
            &format!(
                "UPDATE {}.deployment_runtime SET fencing_epoch = 2",
                scratch.schema
            ),
            &[],
        )
        .await?;
    pool.rebind_fence(scratch.fence(2));
    assert!(matches!(
        first
            .clone()
            .scope(pool.check_external_authority(&tx))
            .await,
        Err(TransactionError::Stale(_))
    ));
    assert!(first.refused());
    let second = pool.capture_fence();
    second
        .clone()
        .scope(pool.check_external_authority(&tx))
        .await?;
    pool.revoke_fence();
    assert!(matches!(
        second
            .clone()
            .scope(pool.check_external_authority(&tx))
            .await,
        Err(TransactionError::Stale(_))
    ));
    assert!(second.refused());
    assert!(scratch.fence_holders().await?.is_empty());
    tx.rollback().await?;
    drop(other);
    drop(client);
    scratch.close().await
}

/// A session of `pool` holding the session-level lock on the scratch token.
async fn held_session(scratch: &Scratch, pool: &Pool) -> Result<DedicatedSession> {
    pool.try_locked_dedicated_session(&scratch.token)
        .await?
        .ok_or_else(|| anyhow::anyhow!("another session holds the scratch key"))
}

/// Whether another session finds the held session's lock taken.
async fn still_locked(scratch: &Scratch) -> Result<bool> {
    let free: bool = scratch
        .admin
        .query_one(
            "SELECT pg_try_advisory_xact_lock(hashtext($1))",
            &[&scratch.token],
        )
        .await?
        .get(0);
    Ok(!free)
}

async fn insert_on(
    pool: &Pool,
    session: &mut DedicatedSession,
    id: &str,
) -> Result<(), TransactionError> {
    pool.fenced_transaction_on(session, async |txn| {
        txn.execute("INSERT INTO writes (id) VALUES ($1)", &[&id])
            .await
    })
    .await
    .map(drop)
}

#[tokio::test]
async fn held_session_transaction_commits_under_the_fence_on_its_own_connection() -> Result<()> {
    let url = gobby_test_support::hub_guard::database_url_for_tests()?;
    let mut scratch = Scratch::open(&url, true).await?;
    scratch
        .pool_url
        .push_str("%20-cdefault_transaction_isolation%3Drepeatable%5C%20read");
    let pool = scratch.pool()?.with_fence(scratch.fence(1));
    let mut session = held_session(&scratch, &pool).await?;
    let connection: i32 = session.query("SELECT pg_backend_pid()", &[]).await?[0].get(0);

    let (inside, pid, isolation) = pool
        .fenced_transaction_on(&mut session, async |txn| {
            let row = txn
                .query_one(
                    "SELECT pg_backend_pid(), current_setting('transaction_isolation')",
                    &[],
                )
                .await?;
            txn.execute("INSERT INTO writes (id) VALUES ('held')", &[])
                .await?;
            let holders = scratch
                .fence_holders()
                .await
                .map_err(|_| TransactionError::Aborted)?;
            Ok::<_, TransactionError>((holders, row.get::<_, i32>(0), row.get::<_, String>(1)))
        })
        .await?;
    let after = scratch.fence_holders().await?;
    let locked = still_locked(&scratch).await?;
    let written = scratch.written().await?;
    scratch.close().await?;

    assert_eq!(pid, connection, "it ran on the held session");
    assert_eq!(inside, vec![(pid, "ShareLock".to_owned())]);
    assert_eq!(isolation, "read committed");
    assert!(after.is_empty(), "COMMIT releases the fence: {after:?}");
    assert!(locked, "the session lock outlives the commit");
    assert_eq!(written, ["held"]);
    Ok(())
}

#[tokio::test]
async fn held_session_transaction_refuses_a_superseded_epoch_and_keeps_its_lock() -> Result<()> {
    let url = gobby_test_support::hub_guard::database_url_for_tests()?;
    let scratch = Scratch::open(&url, true).await?;
    let pool = scratch.pool()?.with_fence(scratch.fence(1));
    let mut session = held_session(&scratch, &pool).await?;
    insert_on(&pool, &mut session, "current").await?;
    scratch.rotate(2).await?;

    let refused = insert_on(&pool, &mut session, "superseded").await;
    let locked = still_locked(&scratch).await?;
    pool.rebind_fence(scratch.fence(2));
    let next = insert_on(&pool, &mut session, "rebound").await;
    let written = scratch.written().await?;
    scratch.close().await?;

    assert_eq!(stale(refused), Some(ROTATED));
    assert!(locked, "the session lock outlives the refusal's rollback");
    assert!(next.is_ok(), "the session is usable again: {next:?}");
    assert_eq!(written, ["current", "rebound"]);
    Ok(())
}

#[tokio::test]
async fn held_session_transaction_refuses_revoked_and_unarmed_pools() -> Result<()> {
    let url = gobby_test_support::hub_guard::database_url_for_tests()?;
    let scratch = Scratch::open(&url, true).await?;
    let unarmed = scratch.pool()?;
    let mut session = held_session(&scratch, &unarmed).await?;
    let unfenced = insert_on(&unarmed, &mut session, "unarmed").await;
    drop(session);

    let revoked = scratch.pool()?.with_fence(scratch.fence(1));
    let mut session = revoked.dedicated_session().await?;
    revoked.revoke_fence();
    let refused = insert_on(&revoked, &mut session, "revoked").await;
    let written = scratch.written().await?;
    scratch.close().await?;

    assert!(
        matches!(unfenced, Err(TransactionError::Unfenced)),
        "{unfenced:?}"
    );
    assert_eq!(stale(refused), Some(StaleAuthority::revoked()));
    assert!(written.is_empty(), "{written:?}");
    Ok(())
}

#[tokio::test]
async fn held_session_transaction_rolls_back_a_failed_body_and_keeps_its_lock() -> Result<()> {
    let url = gobby_test_support::hub_guard::database_url_for_tests()?;
    let scratch = Scratch::open(&url, true).await?;
    let pool = scratch.pool()?.with_fence(scratch.fence(1));
    let mut session = held_session(&scratch, &pool).await?;

    let failed: Result<(), TransactionError> = pool
        .fenced_transaction_on(&mut session, async |txn| {
            txn.execute("INSERT INTO writes (id) VALUES ('undone')", &[])
                .await?;
            Err(TransactionError::DeadlinePassed)
        })
        .await;
    let locked = still_locked(&scratch).await?;
    let next = insert_on(&pool, &mut session, "next").await;
    let written = scratch.written().await?;
    scratch.close().await?;

    assert!(matches!(failed, Err(TransactionError::DeadlinePassed)));
    assert!(locked, "the session lock outlives the rollback");
    assert!(next.is_ok(), "{next:?}");
    assert_eq!(written, ["next"]);
    Ok(())
}

/// A connection lost at COMMIT leaves the outcome unknown.
#[tokio::test]
async fn held_session_transaction_reports_an_unobserved_commit() -> Result<()> {
    let url = gobby_test_support::hub_guard::database_url_for_tests()?;
    let scratch = Scratch::open(&url, true).await?;
    let pool = scratch.pool()?.with_fence(scratch.fence(1));
    let mut session = held_session(&scratch, &pool).await?;

    let lost: Result<(), TransactionError> = pool
        .fenced_transaction_on(&mut session, async |txn| {
            let pid: i32 = txn.query_one("SELECT pg_backend_pid()", &[]).await?.get(0);
            scratch
                .admin
                .execute("SELECT pg_terminate_backend($1, 5000)", &[&pid])
                .await?;
            Ok(())
        })
        .await;
    scratch.close().await?;

    assert!(
        matches!(lost, Err(TransactionError::IndeterminateCommit(_))),
        "{lost:?}"
    );
    Ok(())
}

/// How long a deadline-bound write may wait before the test gives up on it.
const BOUNDED: Duration = Duration::from_secs(3);

/// Sessions of `name` waiting on an advisory lock at the moment of the query, as the admin
/// sees them: a point-in-time count.
async fn fence_waits(admin: &tokio_postgres::Client, name: &str) -> Result<i64> {
    Ok(admin
        .query_one(
            "SELECT count(*) FROM pg_stat_activity WHERE application_name = $1 \
             AND wait_event_type = 'Lock' AND wait_event = 'advisory'",
            &[&name],
        )
        .await?
        .get(0))
}

/// Holds the write fence exclusively, as a takeover does, until the returned client commits.
async fn held_fence(scratch: &Scratch) -> Result<tokio_postgres::Client> {
    let (barrier, connection) = tokio_postgres::connect(&scratch.pool_url, NoTls).await?;
    tokio::spawn(connection);
    barrier.batch_execute("BEGIN").await?;
    barrier
        .query_one(
            "SELECT pg_advisory_xact_lock($1)",
            &[&scratch.fence(0).key()],
        )
        .await?;
    Ok(barrier)
}

fn named_pool(scratch: &Scratch, name: &str) -> Result<Pool> {
    Ok(Pool::build(
        &scratch.pool_url,
        PoolSettings {
            max_size: 2,
            application_name: name.to_owned(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?
    .with_fence(scratch.fence(1)))
}

async fn insert_until(
    pool: &Pool,
    deadline: tokio::time::Instant,
    id: &str,
) -> Result<(), TransactionError> {
    pool.fenced_transaction_until(deadline, None, async |txn| {
        txn.execute("INSERT INTO writes (id) VALUES ($1)", &[&id])
            .await
    })
    .await
    .map(drop)
}

#[tokio::test]
async fn fenced_transaction_until_refuses_a_spent_deadline_before_the_prelude() -> Result<()> {
    let Some(url) = database_url() else {
        return Ok(());
    };
    let scratch = Scratch::open(&url, true).await?;
    let name = "gobby-gdaemon-fence-spent-deadline";
    let pool = named_pool(&scratch, name)?;
    let barrier = held_fence(&scratch).await?;

    let started = Instant::now();
    let spent = tokio::time::Instant::now();
    let outcome = tokio::time::timeout(BOUNDED, insert_until(&pool, spent, "late")).await;
    let elapsed = started.elapsed();
    let left_waiting = fence_waits(&scratch.admin, name).await?;
    barrier.batch_execute("COMMIT").await?;
    let after = insert_fenced(&pool, "after").await;
    let written = scratch.written().await?;
    scratch.close().await?;

    assert!(
        matches!(outcome, Ok(Err(TransactionError::DeadlinePassed))),
        "{outcome:?}"
    );
    assert!(elapsed < Duration::from_secs(1), "{elapsed:?}");
    assert_eq!(left_waiting, 0, "a spent deadline queued a fence wait");
    assert!(
        after.is_ok(),
        "the refused transaction rolled back: {after:?}"
    );
    assert_eq!(written, vec!["after".to_owned()]);
    Ok(())
}

#[tokio::test]
async fn fenced_transaction_until_ends_its_fence_wait_at_the_deadline() -> Result<()> {
    let Some(url) = database_url() else {
        return Ok(());
    };
    let scratch = Scratch::open(&url, true).await?;
    let name = "gobby-gdaemon-fence-wait-deadline";
    let pool = named_pool(&scratch, name)?;
    let barrier = held_fence(&scratch).await?;

    let started = Instant::now();
    let deadline = tokio::time::Instant::now() + Duration::from_millis(500);
    let outcome = tokio::time::timeout(BOUNDED, insert_until(&pool, deadline, "late")).await;
    let elapsed = started.elapsed();
    let left_waiting = fence_waits(&scratch.admin, name).await?;
    barrier.batch_execute("COMMIT").await?;
    let written = scratch.written().await?;
    scratch.close().await?;

    let code = match &outcome {
        Ok(Err(TransactionError::Server(error))) => error.code().map(|code| code.code().to_owned()),
        _ => None,
    };
    assert_eq!(code.as_deref(), Some("55P03"), "{outcome:?}");
    assert!(elapsed < Duration::from_millis(1500), "{elapsed:?}");
    assert_eq!(left_waiting, 0, "the fence wait outlived the deadline");
    assert!(written.is_empty(), "{written:?}");
    Ok(())
}

#[tokio::test]
async fn fenced_transaction_until_rechecks_its_deadline_after_a_slow_checkout() -> Result<()> {
    let Some(url) = database_url() else {
        return Ok(());
    };
    let scratch = Scratch::open(&url, true).await?;
    let name = "gobby-gdaemon-fence-slow-checkout";
    let pool = named_pool(&scratch, name)?;
    let taken = (pool.get().await?, pool.get().await?);
    let barrier = held_fence(&scratch).await?;

    let deadline = tokio::time::Instant::now() + Duration::from_millis(300);
    // Keep both connections until the checkout itself reports the deadline.
    let outcome = tokio::time::timeout(BOUNDED, insert_until(&pool, deadline, "late")).await;
    drop(taken);
    let left_waiting = fence_waits(&scratch.admin, name).await?;
    barrier.batch_execute("COMMIT").await?;
    let written = scratch.written().await?;
    scratch.close().await?;

    assert!(
        matches!(outcome, Ok(Err(TransactionError::DeadlinePassed))),
        "{outcome:?}"
    );
    assert_eq!(
        left_waiting, 0,
        "a deadline spent in checkout queued a fence wait"
    );
    assert!(written.is_empty(), "{written:?}");
    Ok(())
}

/// A one-key lock target for the deadline control.
struct DeadlineKey;

impl crate::postgres_pool::LockTarget for DeadlineKey {
    fn priority(&self) -> i32 {
        1
    }
    fn keys(&self) -> Vec<String> {
        vec!["fence-deadline-control".to_owned()]
    }
}

#[tokio::test]
async fn fenced_transaction_until_charges_its_lock_target_to_the_same_deadline() -> Result<()> {
    let Some(url) = database_url() else {
        return Ok(());
    };
    let scratch = Scratch::open(&url, true).await?;
    let name = "gobby-gdaemon-fence-target-deadline";
    let pool = named_pool(&scratch, name)?;
    let (key_holder, connection) = tokio_postgres::connect(&scratch.pool_url, NoTls).await?;
    tokio::spawn(connection);
    key_holder.batch_execute("BEGIN").await?;
    key_holder
        .query_one(
            "SELECT pg_advisory_xact_lock(hashtext($1))",
            &[&crate::postgres_pool::LockTarget::keys(&DeadlineKey)[0]],
        )
        .await?;
    let barrier = held_fence(&scratch).await?;

    // Charge 600 ms to the observed fence wait on the client's clock. The target
    // gets at most 400 ms on the server, rather than a fresh second.
    let started = tokio::time::Instant::now();
    let deadline = started + Duration::from_secs(1);
    let (outcome, released) = tokio::join!(
        tokio::time::timeout(
            BOUNDED,
            pool.fenced_transaction_until(deadline, Some(&DeadlineKey), async |txn| {
                txn.execute("INSERT INTO writes (id) VALUES ($1)", &[&"late"])
                    .await
            }),
        ),
        async {
            wait_for_lock_wait(&scratch.admin, name).await?;
            tokio::time::pause();
            tokio::time::advance(Duration::from_millis(600)).await;
            tokio::time::resume();
            barrier.batch_execute("COMMIT").await?;
            Ok::<_, anyhow::Error>(())
        },
    );
    let elapsed = started.elapsed();
    released?;
    let left_waiting = fence_waits(&scratch.admin, name).await?;
    key_holder.batch_execute("COMMIT").await?;
    let written = scratch.written().await?;
    scratch.close().await?;

    let code = match &outcome {
        Ok(Err(TransactionError::Server(error))) => error.code().map(|code| code.code().to_owned()),
        _ => None,
    };
    assert_eq!(code.as_deref(), Some("55P03"), "{outcome:?}");
    assert!(elapsed < Duration::from_millis(1300), "{elapsed:?}");
    assert_eq!(
        left_waiting, 0,
        "the lock target's wait outlived the deadline"
    );
    assert!(written.is_empty(), "{written:?}");
    Ok(())
}

/// A dormant pool of two, the minimum, under `name`.
fn dormant_pool(scratch: &Scratch, name: &str) -> Result<Pool> {
    Ok(Pool::build(
        &scratch.pool_url,
        PoolSettings {
            max_size: 2,
            application_name: name.to_owned(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?)
}

async fn insert_until_dormant(
    pool: &Pool,
    deadline: tokio::time::Instant,
    id: &str,
) -> Result<(), TransactionError> {
    pool.transaction_until(deadline, None, async |txn| {
        txn.execute("INSERT INTO writes (id) VALUES ($1)", &[&id])
            .await
    })
    .await
    .map(drop)
}

#[tokio::test]
async fn transaction_until_ends_an_armed_fence_wait_at_the_deadline() -> Result<()> {
    let Some(url) = database_url() else {
        return Ok(());
    };
    let scratch = Scratch::open(&url, true).await?;
    let name = "gobby-gdaemon-until-fence-wait";
    let pool = named_pool(&scratch, name)?;
    let barrier = held_fence(&scratch).await?;

    let started = Instant::now();
    let deadline = tokio::time::Instant::now() + Duration::from_millis(300);
    let outcome =
        tokio::time::timeout(BOUNDED, insert_until_dormant(&pool, deadline, "late")).await;
    let elapsed = started.elapsed();
    let left_waiting = fence_waits(&scratch.admin, name).await?;
    barrier.batch_execute("COMMIT").await?;
    let written = scratch.written().await?;
    scratch.close().await?;

    let ended = match &outcome {
        Ok(Err(TransactionError::DeadlinePassed)) => true,
        Ok(Err(TransactionError::Server(error))) => {
            error.code().map(|code| code.code()) == Some("55P03")
        }
        _ => false,
    };
    assert!(ended, "{outcome:?}");
    assert!(elapsed < Duration::from_secs(1), "{elapsed:?}");
    assert_eq!(left_waiting, 0, "the fence wait outlived the deadline");
    assert!(written.is_empty(), "{written:?}");
    Ok(())
}

#[tokio::test]
async fn transaction_until_ends_its_checkout_wait_at_the_deadline() -> Result<()> {
    let Some(url) = database_url() else {
        return Ok(());
    };
    let scratch = Scratch::open(&url, false).await?;
    let pool = dormant_pool(&scratch, "gobby-gdaemon-until-checkout")?;
    let taken = (pool.get().await?, pool.get().await?);

    let started = Instant::now();
    let deadline = tokio::time::Instant::now() + Duration::from_millis(300);
    // The checkout must return while both connections are still held.
    let outcome =
        tokio::time::timeout(BOUNDED, insert_until_dormant(&pool, deadline, "late")).await;
    let elapsed = started.elapsed();
    drop(taken);
    // A dormant pool is not refused as unfenced.
    let later = tokio::time::Instant::now() + Duration::from_secs(5);
    let after = insert_until_dormant(&pool, later, "after").await;
    let written = scratch.written().await?;
    scratch.close().await?;

    assert!(
        matches!(outcome, Ok(Err(TransactionError::DeadlinePassed))),
        "{outcome:?}"
    );
    assert!(elapsed < Duration::from_secs(1), "{elapsed:?}");
    assert!(after.is_ok(), "{after:?}");
    assert_eq!(written, vec!["after".to_owned()]);
    Ok(())
}

const CANCEL_KEY: &str = "until-cancelled-body";

#[tokio::test]
async fn transaction_until_closes_a_connection_cancelled_in_its_body() -> Result<()> {
    let Some(url) = database_url() else {
        return Ok(());
    };
    let scratch = Scratch::open(&url, false).await?;
    let pool = dormant_pool(&scratch, "gobby-gdaemon-until-cancelled")?;
    // One slot stays taken, so the pool has one connection to lend.
    let kept = pool.get().await?;
    let (holder, connection) = tokio_postgres::connect(&scratch.pool_url, NoTls).await?;
    tokio::spawn(connection);
    holder.batch_execute("BEGIN").await?;
    holder
        .query_one("SELECT pg_advisory_xact_lock(hashtext($1))", &[&CANCEL_KEY])
        .await?;
    let held_from = tokio::time::Instant::now();

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let cancelled = tokio::time::timeout(
        Duration::from_millis(300),
        pool.transaction_until(deadline, None, async |txn| {
            txn.query_one("SELECT pg_advisory_xact_lock(hashtext($1))", &[&CANCEL_KEY])
                .await
        }),
    )
    .await;
    let started = Instant::now();
    let next = tokio::time::timeout(Duration::from_secs(1), async {
        let client = pool.get().await?;
        client.query_one("SELECT 1", &[]).await?;
        anyhow::Ok(())
    })
    .await;
    let elapsed = started.elapsed();
    // The holder keeps its lock for at least 3 s, so no release frees the next checkout.
    tokio::time::sleep_until(held_from + Duration::from_secs(3)).await;
    let still_held: i64 = holder
        .query_one(
            "SELECT count(*) FROM pg_locks WHERE locktype = 'advisory' AND granted \
             AND pid = pg_backend_pid()",
            &[],
        )
        .await?
        .get(0);
    holder.batch_execute("COMMIT").await?;
    drop(kept);
    scratch.close().await?;

    assert!(cancelled.is_err(), "the body was still waiting at 300 ms");
    assert_eq!(still_held, 1, "the holder kept its lock for 3 s");
    assert!(matches!(next, Ok(Ok(()))), "{next:?}");
    assert!(elapsed < Duration::from_millis(500), "{elapsed:?}");
    Ok(())
}

#[tokio::test]
async fn bounded_scope_tightens_both_timeouts_and_puts_them_back() -> Result<()> {
    /// Both timeouts in ms; 0 is unlimited.
    const TIMEOUTS: &str =
        "SELECT (extract(epoch FROM current_setting('lock_timeout')::interval) * 1000)::bigint,
                (extract(epoch FROM current_setting('statement_timeout')::interval) * 1000)::bigint";
    let url = gobby_test_support::hub_guard::database_url_for_tests()?;
    let scratch = Scratch::open(&url, false).await?;
    let pool = dormant_pool(&scratch, "gobby-gdaemon-bounded-scope")?;
    let pair = |row: &tokio_postgres::Row| -> (i64, i64) { (row.get(0), row.get(1)) };
    let mut seen = Vec::new();
    for local in [
        "SET LOCAL lock_timeout = '40s'; SET LOCAL statement_timeout = 0",
        "SET LOCAL lock_timeout = 0; SET LOCAL statement_timeout = '2s'",
    ] {
        seen.push(
            pool.transaction_with_local(Some(local), None, async |txn| {
                let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
                let inside = txn
                    .bounded_scope(deadline, async |scope| {
                        // The second query starts from the first one's bounds.
                        scope.query_opt(TIMEOUTS, &[]).await?;
                        scope.query_opt(TIMEOUTS, &[]).await
                    })
                    .await?;
                let after = txn.query_one(TIMEOUTS, &[]).await?;
                Ok::<_, TransactionError>((inside.as_ref().map(pair), pair(&after)))
            })
            .await?,
        );
    }
    scratch.close().await?;

    let [(Some(loose), loose_after), (Some(strict), strict_after)] = seen[..] else {
        panic!("a scope query returned no row: {seen:?}");
    };
    assert!((1..=5000).contains(&loose.0) && (1..=5000).contains(&loose.1));
    assert_eq!(loose_after, (40_000, 0));
    assert!((2001..=5000).contains(&strict.0), "{strict:?}");
    assert!((1..=2000).contains(&strict.1), "{strict:?}");
    assert_eq!(strict_after, (0, 2000));
    Ok(())
}

#[tokio::test]
async fn bounded_scope_keeps_stricter_timeouts_under_a_transaction_deadline() -> Result<()> {
    let url = gobby_test_support::hub_guard::database_url_for_tests()?;
    let scratch = Scratch::open(&url, false).await?;
    let pool = dormant_pool(&scratch, "gobby-gdaemon-bounded-scope-until")?;
    let now = tokio::time::Instant::now();
    let inside = pool
        .transaction_until(now + Duration::from_secs(10), None, async |txn| {
            txn.query_one(
                "SELECT set_config('lock_timeout', '2s', true),
                        set_config('statement_timeout', '3s', true)",
                &[],
            )
            .await?;
            txn.bounded_scope(now + Duration::from_secs(9), async |scope| {
                scope
                    .query_opt(
                        "SELECT current_setting('lock_timeout')::interval <= '2s'::interval,
                                current_setting('statement_timeout')::interval <= '3s'::interval",
                        &[],
                    )
                    .await
            })
            .await
        })
        .await?;
    scratch.close().await?;

    let inside: Option<(bool, bool)> = inside.map(|row| (row.get(0), row.get(1)));
    assert_eq!(inside, Some((true, true)));
    Ok(())
}

#[tokio::test]
async fn a_bounded_scope_dropped_after_a_query_rolls_its_transaction_back() -> Result<()> {
    let url = gobby_test_support::hub_guard::database_url_for_tests()?;
    let scratch = Scratch::open(&url, false).await?;
    let pool = dormant_pool(&scratch, "gobby-gdaemon-bounded-scope-dropped")?;
    let queried = tokio::sync::Notify::new();
    let outcome = pool
        .transaction(None, async |txn| {
            txn.execute("INSERT INTO writes (id) VALUES ('dropped')", &[])
                .await?;
            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            let scope = txn.bounded_scope(deadline, async |scope| {
                scope.query_opt("SELECT 1", &[]).await?;
                queried.notify_one();
                std::future::pending::<Result<(), TransactionError>>().await
            });
            tokio::select! {
                ended = scope => ended,
                () = queried.notified() => Ok(()),
            }
        })
        .await;
    let written = scratch.written().await?;
    scratch.close().await?;

    assert!(
        matches!(outcome, Err(TransactionError::Aborted)),
        "{outcome:?}"
    );
    assert!(written.is_empty(), "{written:?}");
    Ok(())
}

// RED 5163 F9: a capture remembers a refusal of a transaction it bound, for the request that
// took it. Each set row FAILS at RED, where the reader answers false; each clear row guards.

#[tokio::test]
async fn refusal_flag_is_set_by_a_revoked_capture_and_seen_by_its_clones() -> Result<()> {
    let url = database_url().expect("set DATABASE_URL to the isolated test hub");
    let scratch = Scratch::open(&url, true).await?;
    let pool = std::sync::Arc::new(scratch.pool()?.with_fence(scratch.fence(1)));
    pool.revoke_fence();
    let admitted = pool.capture_fence();
    let (refused, seen_inside) = admitted
        .clone()
        .scope(async {
            let carried = tokio::spawn(FenceCapture::carry({
                let pool = std::sync::Arc::clone(&pool);
                async move { insert(&pool, "carried").await }
            }));
            (carried.await, FenceCapture::current_refused())
        })
        .await;
    scratch.close().await?;

    assert_eq!(stale(refused?), Some(StaleAuthority::revoked()));
    assert!(
        seen_inside,
        "the request's scope sees its carried task's refusal"
    );
    assert!(
        admitted.refused(),
        "the request's capture keeps the refusal"
    );
    Ok(())
}

#[tokio::test]
async fn refusal_flag_is_set_by_a_risen_epoch() -> Result<()> {
    let url = database_url().expect("set DATABASE_URL to the isolated test hub");
    let scratch = Scratch::open(&url, true).await?;
    let pool = scratch.pool()?.with_fence(scratch.fence(1));
    let admitted = pool.capture_fence();
    scratch.rotate(2).await?;
    let refused = admitted.clone().scope(insert(&pool, "late")).await;
    let later = pool.capture_fence();
    scratch.close().await?;

    assert_eq!(stale(refused), Some(ROTATED));
    assert!(
        admitted.refused(),
        "the prelude's epoch check sets the flag"
    );
    assert!(!later.refused(), "a capture taken afterwards starts clear");
    Ok(())
}

#[tokio::test]
async fn refusal_flag_is_set_by_a_revoked_snapshot() -> Result<()> {
    let url = database_url().expect("set DATABASE_URL to the isolated test hub");
    let scratch = Scratch::open(&url, true).await?;
    let pool = scratch.pool()?.with_fence(scratch.fence(1));
    pool.revoke_fence();
    let admitted = pool.capture_fence();
    let refused: Result<(), TransactionError> = admitted
        .clone()
        .scope(pool.read_snapshot(async |_| Ok(())))
        .await;
    scratch.close().await?;

    assert_eq!(stale(refused), Some(StaleAuthority::revoked()));
    assert!(
        admitted.refused(),
        "the snapshot's revoked arm sets the flag"
    );
    Ok(())
}

#[tokio::test]
async fn refusal_flag_stays_clear_after_other_failures_and_other_pools() -> Result<()> {
    let url = database_url().expect("set DATABASE_URL to the isolated test hub");
    let scratch = Scratch::open(&url, true).await?;

    // A lock timeout on the fence.
    let name = "gobby-gdaemon-fence-flag-lock-timeout";
    let pool = named_pool(&scratch, name)?;
    let timed_out = pool.capture_fence();
    let barrier = held_fence(&scratch).await?;
    let deadline = tokio::time::Instant::now() + Duration::from_millis(300);
    let waited = timed_out
        .clone()
        .scope(insert_until(&pool, deadline, "waited"))
        .await;
    barrier.batch_execute("COMMIT").await?;

    // A refusal on another pool inside this pool's capture.
    let other = scratch.pool()?.with_fence(scratch.fence(1));
    other.revoke_fence();
    let bystander = pool.capture_fence();
    let elsewhere = bystander.clone().scope(insert(&other, "elsewhere")).await;

    // A write that commits.
    let committed = pool.capture_fence();
    let wrote = committed.clone().scope(insert(&pool, "wrote")).await;
    let fence = scratch.fence(1);
    scratch.close().await?;

    // A connection that is never made.
    let unreachable = Pool::build(
        "postgresql://gobby_test:gobby_test@127.0.0.1:1/gobby_test",
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-fence-flag-unreachable".into(),
            acquire_timeout: Duration::from_secs(2),
        },
    )?
    .with_fence(fence);
    let lost = unreachable.capture_fence();
    let failed = lost.clone().scope(insert(&unreachable, "lost")).await;

    assert!(
        matches!(waited, Err(TransactionError::Server(_))),
        "{waited:?}"
    );
    assert!(!timed_out.refused(), "a lock timeout is not a refusal");
    assert_eq!(stale(elsewhere), Some(StaleAuthority::revoked()));
    assert!(
        !bystander.refused(),
        "another pool's refusal is not this capture's"
    );
    assert!(wrote.is_ok(), "{wrote:?}");
    assert!(!committed.refused());
    assert!(failed.is_err() && stale(failed).is_none());
    assert!(!lost.refused(), "a failed connection is not a refusal");
    Ok(())
}

/// A pool that never connects: these rows only ask it when a turn ends.
fn unconnected_pool() -> Result<Pool> {
    Ok(Pool::build(
        "postgresql://gobby_test:gobby_test@127.0.0.1:1/gobby_test",
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-fence-limit".into(),
            acquire_timeout: Duration::from_secs(2),
        },
    )?)
}

/// How long a transaction started now may take, or `None` when it is refused at once.
fn granted(pool: &Pool, explicit: Option<Duration>) -> Option<Duration> {
    let now = tokio::time::Instant::now();
    let (turn, deadline) = pool.turn(explicit.map(|after| now + after)).ok()?;
    drop(turn);
    deadline.map(|deadline| deadline - now)
}

const LIMIT: Duration = Duration::from_secs(10);
const MINIMUM: Duration = Duration::from_secs(2);

#[tokio::test(start_paused = true)]
async fn a_shared_limit_is_used_up_by_its_turns_alone() -> Result<()> {
    let pool = unconnected_pool()?;
    let capture = pool.capture_fence().with_shared_limit(LIMIT, MINIMUM);
    capture
        .clone()
        .scope(async {
            assert_eq!(granted(&pool, None), Some(LIMIT));
            tokio::time::advance(LIMIT).await;
            assert_eq!(granted(&pool, None), Some(LIMIT), "time outside is free");

            let turn = pool.limited_turn()?;
            tokio::time::advance(Duration::from_secs(4)).await;
            let nested = turn.scope(async { granted(&pool, None) }).await;
            let rest = Some(Duration::from_secs(6));
            assert_eq!(nested, rest, "it ends with its turn");
            drop(turn);
            assert_eq!(granted(&pool, None), rest);
            assert!(!capture.shared_limit_used_up());

            let turn = pool.limited_turn()?;
            tokio::time::advance(Duration::from_secs(6)).await;
            drop(turn);
            assert!(capture.shared_limit_used_up());
            assert_eq!(granted(&pool, None), Some(MINIMUM));
            let tighter = Duration::from_secs(1);
            assert_eq!(granted(&pool, Some(tighter)), Some(tighter));
            assert_eq!(granted(&pool, Some(Duration::ZERO)), None);
            anyhow::Ok(())
        })
        .await?;

    let bare = pool
        .capture_fence()
        .with_shared_limit(LIMIT, Duration::ZERO);
    bare.scope(async {
        let turn = pool.limited_turn()?;
        tokio::time::advance(LIMIT).await;
        drop(turn);
        assert_eq!(granted(&pool, None), None, "no minimum refuses");
        Ok(())
    })
    .await
}

#[tokio::test(start_paused = true)]
async fn a_cutoff_ends_every_step_and_spares_carried_work() -> Result<()> {
    let pool = unconnected_pool()?;
    let cutoff = tokio::time::Instant::now() + MINIMUM;
    pool.capture_fence()
        .with_cutoff(cutoff, LIMIT)
        .scope(async {
            assert_eq!(FenceCapture::cutoff(), Some(cutoff));
            assert_eq!(granted(&pool, None), Some(MINIMUM));
            assert_eq!(granted(&pool, Some(LIMIT)), Some(MINIMUM));
            let carried = FenceCapture::carry(async {
                assert_eq!(FenceCapture::cutoff(), None);
                granted(&pool, None)
            });
            assert_eq!(FenceCapture::cut(async { 1 }).await.ok(), Some(1));
            let held = FenceCapture::cut(std::future::pending::<()>()).await;
            assert!(matches!(held, Err(TransactionError::DeadlinePassed)));
            assert_eq!(tokio::time::Instant::now(), cutoff);

            assert_eq!(granted(&pool, None), None);
            let late = FenceCapture::cut(async { unreachable!("started past the cutoff") });
            assert!(matches!(late.await, Err(TransactionError::DeadlinePassed)));
            assert_eq!(carried.await, Some(LIMIT));
        })
        .await;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn work_carried_apart_does_not_draw_on_the_shared_limit() -> Result<()> {
    let pool = unconnected_pool()?;
    pool.capture_fence()
        .with_shared_limit(LIMIT, MINIMUM)
        .scope(async {
            let turn = pool.limited_turn()?;
            tokio::time::advance(LIMIT).await;
            drop(turn);
            let shared = FenceCapture::carry(async { granted(&pool, None) }).await;
            assert_eq!(shared, Some(MINIMUM));
            let apart = FenceCapture::carry_apart(async { granted(&pool, None) }).await;
            assert_eq!(apart, Some(LIMIT));
            Ok(())
        })
        .await
}
