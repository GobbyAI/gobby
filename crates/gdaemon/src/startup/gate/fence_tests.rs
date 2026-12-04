//! Review finding 4 on the test hub: a predecessor's write against the successor's gate.
//!
//! The predecessor's transaction runs the production prelude, the contract text through gcore's
//! [`prelude`] helper: on an armed native pool through `Pool::transaction`, and on a hub-named
//! raw session (the Python worker's connection family) by the same two commands. Each case has
//! its own token, so its fence key and hub prefix are its own.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use gobby_core::deployment::terminal_fence_key;
use gobby_core::postgres_pool::{Transaction as PoolTransaction, TransactionError};
use gobby_core::write_fence::{StaleAuthority, WriteFence, prelude};
use tokio::sync::oneshot;
use tokio::time::{Instant, sleep, timeout};

use super::tests::hub::{Hub, Session, hub_case};
use super::*;
use crate::lease::ActiveDaemonLease;

/// A deadline that leaves exactly one attempt (an attempt needs 11 s of budget).
const ONE_ATTEMPT: Duration = Duration::from_secs(12);

fn request(token: &str) -> GateRequest<'_> {
    GateRequest {
        token,
        exclude_family: None,
        deadline: ONE_ATTEMPT,
    }
}

/// Stand-in task and memory tables the runtime role may write, and the epoch row it may read.
async fn writable_tables(hub: &Hub) -> Result<()> {
    let schema = hub.schema();
    hub.admin
        .client
        .batch_execute(&format!(
            "CREATE TABLE {schema}.tasks (id text PRIMARY KEY); \
             CREATE TABLE {schema}.memories (id text PRIMARY KEY); \
             GRANT SELECT, INSERT ON {schema}.tasks, {schema}.memories TO gobby_daemon_runtime; \
             GRANT SELECT ON {schema}.deployment_runtime TO gobby_daemon_runtime"
        ))
        .await?;
    Ok(())
}

/// The task and memory rows any predecessor committed.
async fn committed(hub: &Hub) -> Result<i64> {
    let schema = hub.schema();
    Ok(hub
        .admin
        .client
        .query_one(
            &format!(
                "SELECT (SELECT count(*) FROM {schema}.tasks) \
                 + (SELECT count(*) FROM {schema}.memories)"
            ),
            &[],
        )
        .await?
        .try_get(0)?)
}

/// A predecessor's business SQL: one task write and one memory write.
async fn task_and_memory(txn: &PoolTransaction<'_>) -> Result<(), TransactionError> {
    txn.execute("INSERT INTO tasks (id) VALUES ('predecessor-task')", &[])
        .await?;
    txn.execute(
        "INSERT INTO memories (id) VALUES ('predecessor-memory')",
        &[],
    )
    .await?;
    Ok(())
}

/// A predecessor lease's epoch: acquired, read, and released, so the successor can acquire.
async fn predecessor_epoch(hub: &Hub) -> Result<i64> {
    let mut predecessor = hub.lease()?;
    ensure!(predecessor.try_acquire().await?, "the predecessor acquires");
    let epoch = predecessor
        .fence()
        .context("a held lease has a fence")?
        .epoch;
    predecessor.release().await?;
    Ok(epoch)
}

/// The successor: a fresh lease, acquired, which rotates the epoch.
async fn successor(hub: &Hub) -> Result<(ActiveDaemonLease, i64)> {
    let mut lease = hub.lease()?;
    ensure!(lease.try_acquire().await?, "the successor acquires");
    let epoch = lease.fence().context("a held lease has a fence")?.epoch;
    Ok((lease, epoch))
}

/// Waits up to five seconds for the backend named `name` to block on an advisory lock.
async fn waits_on_fence(hub: &Hub, name: &str) -> Result<()> {
    let until = Instant::now() + Duration::from_secs(5);
    while Instant::now() < until {
        let waiting: bool = hub
            .admin
            .client
            .query_one(
                "SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE application_name = $1 \
                 AND wait_event_type = 'Lock' AND wait_event = 'advisory')",
                &[&name],
            )
            .await?
            .try_get(0)?;
        if waiting {
            return Ok(());
        }
        sleep(Duration::from_millis(20)).await;
    }
    anyhow::bail!("{name} never queued on the fence")
}

/// A hub-named raw session's prelude: the production commands, in order, on an open
/// transaction. Returns the epoch it read.
async fn raw_prelude(hub: &Hub, session: &Session) -> Result<Option<i64>> {
    let token = hub.token.as_str();
    let fence = WriteFence::new(token, 0);
    session
        .client
        .batch_execute(&format!("SET search_path TO {}; BEGIN", hub.schema()))
        .await?;
    session
        .client
        .query_one(prelude().lock.as_str(), &[&fence.key()])
        .await?;
    Ok(session
        .client
        .query_opt(prelude().epoch.as_str(), &[&token])
        .await?
        .map(|row| row.try_get(0))
        .transpose()?)
}

fn stale<T>(outcome: &Result<T, TransactionError>) -> Option<StaleAuthority> {
    match outcome {
        Err(TransactionError::Stale(stale)) => Some(*stale),
        _ => None,
    }
}

/// (a) The predecessor's shared lock queues behind the exclusive barrier before the new epoch
/// commits; the rotation commits and the barrier is released. The same transaction then reads
/// the epoch after its grant and refuses its task and memory writes.
#[tokio::test]
async fn queued_predecessor_reads_the_rotated_epoch() -> Result<()> {
    hub_case(async |hub| {
        writable_tables(hub).await?;
        let old = predecessor_epoch(hub).await?;
        let name = "gobby-gdaemon-gate-fixture-queued-predecessor";
        let pool = hub.armed_pool(name, WriteFence::new(&hub.token, old))?;
        let barrier = hub.session("gdaemon-gate-fixture-barrier").await?;
        barrier.client.batch_execute("BEGIN").await?;
        barrier
            .client
            .query_one(
                "SELECT pg_advisory_xact_lock($1)",
                &[&terminal_fence_key(&hub.token)],
            )
            .await?;
        let queued = tokio::spawn({
            let pool = Arc::clone(&pool);
            async move { pool.transaction(None, task_and_memory).await }
        });
        waits_on_fence(hub, name).await?;

        let (mut lease, new) = successor(hub).await?;
        barrier.client.batch_execute("COMMIT").await?;
        let refused = timeout(Duration::from_secs(10), queued).await??;

        assert_eq!(
            stale(&refused),
            Some(StaleAuthority {
                expected: Some(old),
                found: Some(new)
            }),
            "the queued predecessor reads the epoch committed before its grant: {refused:?}"
        );
        assert_eq!(
            sever_predecessors(&mut lease, request(&hub.token)).await,
            Ok(()),
            "the successor's gate admits"
        );
        assert_eq!(
            committed(hub).await?,
            0,
            "no task or memory write committed"
        );
        lease.release().await
    })
    .await
}

/// (b) A hub-named predecessor already past its epoch read holds the shared lock. The real gate
/// terminates it before it admits the successor, so it cannot hold the lock across a successful
/// exclusive gate, and its writes never commit.
#[tokio::test]
async fn predecessor_past_its_epoch_read_is_ended_before_admission() -> Result<()> {
    hub_case(async |hub| {
        writable_tables(hub).await?;
        let old = predecessor_epoch(hub).await?;
        let holder = hub.predecessor("past-epoch-read").await?;
        let read = raw_prelude(hub, &holder).await?;
        assert_eq!(read, Some(old), "the predecessor passed its epoch read");

        let (mut lease, _) = successor(hub).await?;
        let severed = sever_predecessors(&mut lease, request(&hub.token)).await;

        assert_eq!(severed, Ok(()), "the gate admits once the holder is gone");
        assert!(
            hub.gone_within(holder.pid).await?,
            "the holder {} was terminated",
            holder.pid
        );
        let late = holder
            .client
            .batch_execute(
                "INSERT INTO tasks (id) VALUES ('late-task'); \
                 INSERT INTO memories (id) VALUES ('late-memory'); COMMIT",
            )
            .await;
        assert!(late.is_err(), "the terminated holder commits nothing");
        assert_eq!(committed(hub).await?, 0);
        lease.release().await
    })
    .await
}

/// (c) A predecessor's fresh checkout after the gate is refused.
#[tokio::test]
async fn fresh_predecessor_checkout_after_the_gate_is_refused() -> Result<()> {
    hub_case(async |hub| {
        writable_tables(hub).await?;
        let old = predecessor_epoch(hub).await?;
        let (mut lease, new) = successor(hub).await?;
        assert_eq!(
            sever_predecessors(&mut lease, request(&hub.token)).await,
            Ok(())
        );

        let pool = hub.armed_pool(
            "gobby-gdaemon-gate-fixture-fresh-checkout",
            WriteFence::new(&hub.token, old),
        )?;
        let refused = pool.transaction(None, task_and_memory).await;

        assert_eq!(
            stale(&refused),
            Some(StaleAuthority {
                expected: Some(old),
                found: Some(new)
            }),
            "{refused:?}"
        );
        assert_eq!(committed(hub).await?, 0);
        lease.release().await
    })
    .await
}

/// (d) A native holder the gate cannot terminate (outside the hub prefix) stays in its
/// transaction past the gate's budget: the gate fails closed and admits nothing.
#[tokio::test]
async fn stuck_native_holder_fails_the_gate_closed() -> Result<()> {
    hub_case(async |hub| {
        writable_tables(hub).await?;
        let old = predecessor_epoch(hub).await?;
        let pool = hub.armed_pool(
            "gobby-gdaemon-gate-fixture-stuck",
            WriteFence::new(&hub.token, old),
        )?;
        let (entered, entered_rx) = oneshot::channel::<()>();
        let (finish, finish_rx) = oneshot::channel::<()>();
        let stuck = tokio::spawn({
            let pool = Arc::clone(&pool);
            async move {
                pool.transaction(None, async |txn| {
                    let _ = entered.send(());
                    let _ = finish_rx.await;
                    txn.query_one("SELECT 1", &[]).await.map(drop)
                })
                .await
            }
        });
        entered_rx.await?;

        let (mut lease, _) = successor(hub).await?;
        let severed = sever_predecessors(&mut lease, request(&hub.token)).await;

        assert!(
            matches!(&severed, Err(GateError::Failed(message))
                if message.starts_with("Predecessor fence deadline expired (")),
            "a held shared fence fails the gate closed: {severed:?}"
        );
        let _ = finish.send(());
        let _ = timeout(Duration::from_secs(10), stuck).await?;
        lease.release().await
    })
    .await
}

/// (d) A hub-named holder that arrives after the gate's pre-wait termination and takes the
/// shared lock blocks the exclusive wait: with one attempt's budget the gate fails closed.
#[tokio::test]
async fn late_holder_fails_the_gate_closed() -> Result<()> {
    hub_case(async |hub| {
        writable_tables(hub).await?;
        let (mut lease, _) = successor(hub).await?;
        let pause = Arc::new(GatePause::at(PausePoint::BeforeLock));
        let late;
        let severed = {
            let gate = sever_with(&mut lease, request(&hub.token), Some(Arc::clone(&pause)));
            tokio::pin!(gate);
            let reached = tokio::select! {
                () = pause.reached() => true,
                _ = &mut gate => false,
                () = sleep(Duration::from_secs(10)) => false,
            };
            assert!(reached, "the gate reached its exclusive wait");
            let holder = hub.predecessor("late-holder").await?;
            raw_prelude(hub, &holder).await?;
            late = holder;
            pause.resume();
            timeout(Duration::from_secs(20), &mut gate).await?
        };

        assert!(
            matches!(&severed, Err(GateError::Failed(_))),
            "a late holder fails the gate closed: {severed:?}"
        );
        drop(late);
        lease.release().await
    })
    .await
}

/// A lifetime admits under the write fence its held lease reads after the heartbeat. A loss
/// published on another task in between leaves that fence, the epoch the heartbeat verified,
/// so the lifetime never admits unfenced; a successor's rotation then refuses its writes.
#[tokio::test]
async fn a_held_lease_keeps_its_write_fence_through_a_concurrent_loss() -> Result<()> {
    hub_case(async |hub| {
        let (mut lease, epoch) = successor(hub).await?;
        lease.heartbeat().await?;
        lease.loss().publish();
        assert_eq!(
            lease.write_fence(),
            Some(WriteFence::new(&hub.token, epoch)),
            "a loss published after the heartbeat left the lifetime without a write fence"
        );
        lease.release().await
    })
    .await
}
