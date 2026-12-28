//! A fence whose lease was lost refuses new transactions while the epoch is still unchanged.

use super::*;

/// Whether an exclusive holder of the fence lock would have to wait.
async fn successor_waits(scratch: &Scratch) -> Result<bool> {
    let free: bool = scratch
        .admin
        .query_one(
            "SELECT pg_try_advisory_xact_lock($1)",
            &[&scratch.fence(0).key()],
        )
        .await?
        .get(0);
    Ok(!free)
}

async fn until(what: &str, ready: impl Fn() -> bool) -> Result<()> {
    let until = Instant::now() + Duration::from_secs(5);
    while !ready() {
        anyhow::ensure!(Instant::now() < until, "{what} never happened");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    Ok(())
}

#[test]
fn clones_share_the_mark_and_equality_ignores_it() {
    let fence = WriteFence::new("0123456789abcdef", 1);
    let clone = fence.clone();
    let same_epoch = WriteFence::new("0123456789abcdef", 1);
    assert!(!clone.is_lost());

    fence.mark_lost();

    assert!(clone.is_lost(), "a clone names the same lease");
    assert!(!same_epoch.is_lost(), "a fence built anew has its own mark");
    assert_eq!(fence, same_epoch);
}

#[tokio::test]
async fn a_lost_fence_refuses_a_new_transaction_before_its_checkout() -> Result<()> {
    let Some(url) = database_url() else {
        return Ok(());
    };
    let scratch = Scratch::open(&url, true).await?;
    let fence = scratch.fence(1);
    let pool = scratch.pool()?.with_fence(fence.clone());
    fence.mark_lost();

    let plain = insert(&pool, "plain").await;
    let fenced = insert_fenced(&pool, "fenced").await;
    let connections = pool.status().size;
    let written = scratch.written().await?;
    scratch.close().await?;

    assert_eq!(stale(plain), Some(StaleAuthority::revoked()));
    assert_eq!(stale(fenced), Some(StaleAuthority::revoked()));
    assert_eq!(connections, 0, "no connection was opened");
    assert!(written.is_empty(), "{written:?}");
    Ok(())
}

#[tokio::test]
async fn a_lost_fence_refuses_a_transaction_on_a_held_session() -> Result<()> {
    let Some(url) = database_url() else {
        return Ok(());
    };
    let scratch = Scratch::open(&url, true).await?;
    let fence = scratch.fence(1);
    let pool = scratch.pool()?.with_fence(fence.clone());
    let mut session = held_session(&scratch, &pool).await?;
    let before = insert_on(&pool, &mut session, "before").await;
    fence.mark_lost();

    let after = insert_on(&pool, &mut session, "after").await;
    drop(session);
    let written = scratch.written().await?;
    scratch.close().await?;

    assert!(before.is_ok(), "{before:?}");
    assert_eq!(stale(after), Some(StaleAuthority::revoked()));
    assert_eq!(written, vec!["before".to_owned()]);
    Ok(())
}

#[tokio::test]
async fn a_capture_taken_before_the_loss_refuses_and_is_flagged() -> Result<()> {
    let Some(url) = database_url() else {
        return Ok(());
    };
    let scratch = Scratch::open(&url, true).await?;
    let fence = scratch.fence(1);
    let pool = scratch.pool()?.with_fence(fence.clone());
    let plain = pool.capture_fence();
    let fenced = plain.with_own_flag();
    let before = plain.clone().scope(insert(&pool, "before")).await;
    fence.mark_lost();

    let refused = plain.clone().scope(insert(&pool, "plain")).await;
    let refused_fenced = fenced.clone().scope(insert_fenced(&pool, "fenced")).await;
    let written = scratch.written().await?;
    scratch.close().await?;

    assert!(before.is_ok(), "{before:?}");
    assert_eq!(stale(refused), Some(StaleAuthority::revoked()));
    assert_eq!(stale(refused_fenced), Some(StaleAuthority::revoked()));
    assert!(plain.refused() && fenced.refused());
    assert!(!plain.is_current() && !plain.is_current_for(&pool));
    assert_eq!(written, vec!["before".to_owned()]);
    Ok(())
}

#[tokio::test]
async fn a_transaction_waiting_for_the_fence_lock_is_refused_after_the_loss() -> Result<()> {
    let Some(url) = database_url() else {
        return Ok(());
    };
    let name = "gobby-gdaemon-lost-lock";
    let scratch = Scratch::open(&url, true).await?;
    let barrier = held_fence(&scratch).await?;
    let fence = scratch.fence(1);
    let pool = std::sync::Arc::new(named_pool(&scratch, name)?);
    pool.rebind_fence(fence.clone());
    let queued = tokio::spawn({
        let pool = pool.clone();
        async move { insert(&pool, "queued").await }
    });
    wait_for_lock_wait(&scratch.admin, name).await?;

    fence.mark_lost();
    barrier.batch_execute("COMMIT").await?;
    let outcome = queued.await?;
    let written = scratch.written().await?;
    scratch.close().await?;

    assert_eq!(stale(outcome), Some(StaleAuthority::revoked()));
    assert!(written.is_empty(), "the epoch never changed: {written:?}");
    Ok(())
}

#[tokio::test]
async fn a_transaction_waiting_for_a_connection_is_refused_after_the_loss() -> Result<()> {
    let Some(url) = database_url() else {
        return Ok(());
    };
    let scratch = Scratch::open(&url, true).await?;
    let fence = scratch.fence(1);
    let pool = std::sync::Arc::new(scratch.pool()?.with_fence(fence.clone()));
    let taken = (pool.get().await?, pool.get().await?);
    let queued = tokio::spawn({
        let pool = pool.clone();
        async move { insert(&pool, "queued").await }
    });
    until("the checkout wait", || pool.status().waiting == 1).await?;

    fence.mark_lost();
    drop(taken);
    let outcome = queued.await?;
    let written = scratch.written().await?;
    scratch.close().await?;

    assert_eq!(stale(outcome), Some(StaleAuthority::revoked()));
    assert!(written.is_empty(), "{written:?}");
    Ok(())
}

/// The last check has passed, so the caller gets the true result, and a successor waits for it.
#[tokio::test]
async fn a_transaction_past_its_last_check_commits_and_a_successor_waits_for_it() -> Result<()> {
    let Some(url) = database_url() else {
        return Ok(());
    };
    let scratch = Scratch::open(&url, true).await?;
    let fence = scratch.fence(1);
    let pool = scratch.pool()?.with_fence(fence.clone());

    let running = pool
        .transaction(None, async |txn| {
            fence.mark_lost();
            txn.execute("INSERT INTO writes (id) VALUES ('running')", &[])
                .await?;
            successor_waits(&scratch)
                .await
                .map_err(|_| TransactionError::Aborted)
        })
        .await;
    let waits_after = successor_waits(&scratch).await?;
    let written = scratch.written().await?;
    scratch.close().await?;

    assert!(matches!(running, Ok(true)), "{running:?}");
    assert!(!waits_after, "the commit releases the fence");
    assert_eq!(written, vec!["running".to_owned()]);
    Ok(())
}

/// The fences compare equal, so arming the pool with the new one may not be skipped as a repeat.
#[tokio::test]
async fn a_new_lease_writes_while_the_old_capture_stays_refused() -> Result<()> {
    let Some(url) = database_url() else {
        return Ok(());
    };
    let scratch = Scratch::open(&url, true).await?;
    let lost = scratch.fence(1);
    let pool = scratch.pool()?.with_fence(lost.clone());
    let old = pool.capture_fence();
    lost.mark_lost();
    pool.rebind_fence(scratch.fence(1));

    let new = insert(&pool, "new-lease").await;
    let late = old.clone().scope(insert(&pool, "old-lease")).await;
    let written = scratch.written().await?;
    scratch.close().await?;

    assert!(new.is_ok(), "{new:?}");
    assert_eq!(stale(late), Some(StaleAuthority::revoked()));
    assert!(!old.is_current_for(&pool), "an equal fence of a lost lease");
    assert_eq!(written, vec!["new-lease".to_owned()]);
    Ok(())
}

#[tokio::test]
async fn external_authority_ends_with_the_lost_lease() -> Result<()> {
    let Some(url) = database_url() else {
        return Ok(());
    };
    let scratch = Scratch::open(&url, true).await?;
    let fence = scratch.fence(1);
    let pool = scratch.pool()?.with_fence(fence.clone());
    let capture = pool.capture_fence();
    let mut client = pool.get().await?;
    let tx = client.transaction().await?;
    let before = pool.check_external_authority(&tx).await;
    fence.mark_lost();

    let after = capture
        .clone()
        .scope(pool.check_external_authority(&tx))
        .await;
    tx.rollback().await?;
    drop(client);
    scratch.close().await?;

    assert!(before.is_ok(), "{before:?}");
    assert_eq!(stale(after), Some(StaleAuthority::revoked()));
    assert!(capture.refused());
    Ok(())
}

#[tokio::test]
async fn a_snapshot_still_reads_after_the_loss() -> Result<()> {
    let Some(url) = database_url() else {
        return Ok(());
    };
    let scratch = Scratch::open(&url, true).await?;
    let fence = scratch.fence(1);
    let pool = scratch.pool()?.with_fence(fence.clone());
    fence.mark_lost();

    let read: Result<i64, TransactionError> = pool
        .read_snapshot(async |txn| {
            Ok(txn
                .query_one("SELECT count(*) FROM writes", &[])
                .await?
                .get(0))
        })
        .await;
    scratch.close().await?;

    assert!(matches!(read, Ok(0)), "{read:?}");
    Ok(())
}
