use std::io::{self, Write};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use gobby_agents::coordination_wait::{WaitCondition, WaitRequest};
use gobby_agents::messaging::{Message, WakeDispatcher, WakeOutcome};
use gobby_core::domain_error::DomainError;
use gobby_core::route_family::BoxFut;
use gobby_daemon::coordination_wait::DeliveryWorker;

use super::*;

const LIMIT: Duration = Duration::from_secs(10);
const KEY_MARKER: &str = "fixture-private-coordination-key";

#[derive(Clone, Default)]
struct CapturedLog(Arc<Mutex<Vec<u8>>>);

impl Write for CapturedLog {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().expect("log buffer").write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[derive(Default)]
struct Wakes {
    ids: Mutex<Vec<Uuid>>,
    fail_next: AtomicBool,
}

#[derive(Default)]
struct PausedWake {
    entered: tokio::sync::Notify,
    resume: tokio::sync::Notify,
    wakes: Wakes,
}

impl WakeDispatcher for PausedWake {
    fn dispatch<'a>(
        &'a self,
        messages: &'a [Message],
    ) -> BoxFut<'a, Result<Vec<WakeOutcome>, DomainError>> {
        Box::pin(async move {
            self.entered.notify_one();
            self.resume.notified().await;
            self.wakes.dispatch(messages).await
        })
    }
}

impl Wakes {
    fn count(&self) -> usize {
        self.ids.lock().expect("wakes").len()
    }
}

impl WakeDispatcher for Wakes {
    fn dispatch<'a>(
        &'a self,
        messages: &'a [Message],
    ) -> BoxFut<'a, Result<Vec<WakeOutcome>, DomainError>> {
        Box::pin(async move {
            self.ids
                .lock()
                .expect("wakes")
                .extend(messages.iter().map(|message| message.id));
            if self.fail_next.swap(false, Ordering::Relaxed) {
                return Err(DomainError::internal(std::io::Error::other(
                    "fixture live dispatcher failure",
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

async fn register(pool: &Pool, key: &str) -> Result<String> {
    register_condition(pool, WAITER, WaitCondition::Key(key), 900.0).await
}

async fn register_condition(
    pool: &Pool,
    waiter: Uuid,
    condition: WaitCondition<'_>,
    timeout_seconds: f64,
) -> Result<String> {
    Ok(CoordinationWaits(pool)
        .register(WaitRequest {
            waiter,
            owner: OWNER,
            condition,
            timeout_seconds,
        })
        .await?
        .id)
}

async fn wait_for_delivery(pool: &Pool, id: &str) -> Result<()> {
    let client = pool.get().await?;
    tokio::time::timeout(LIMIT, async {
        let mut check = tokio::time::interval(Duration::from_millis(25));
        check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            check.tick().await;
            let delivered = client
                .query_one(
                    "SELECT delivered_at IS NOT NULL FROM coordination_waits WHERE id = $1",
                    &[&id],
                )
                .await?
                .get::<_, bool>(0);
            if delivered {
                return Ok::<_, tokio_postgres::Error>(());
            }
        }
    })
    .await??;
    Ok(())
}

async fn wait_for_wakes(wakes: &Wakes, count: usize) -> Result<()> {
    tokio::time::timeout(LIMIT, async {
        let mut check = tokio::time::interval(Duration::from_millis(25));
        while wakes.count() < count {
            check.tick().await;
        }
    })
    .await?;
    assert_eq!(wakes.count(), count);
    Ok(())
}

async fn stored(pool: &Pool, id: &str) -> Result<(String, bool, i64)> {
    let row = pool
        .get()
        .await?
        .query_one(
            "SELECT outcome, delivered_at IS NOT NULL,
                (SELECT count(*) FROM inter_session_messages
                 WHERE message_type = 'completion_notification'
                   AND metadata_json->>'completion_id' = w.id)
         FROM coordination_waits w WHERE id = $1",
            &[&id],
        )
        .await?;
    Ok((row.get(0), row.get(1), row.get(2)))
}

#[test]
fn shutdown_then_restart_recovers_backlog_once() -> Result<()> {
    fixture(async |pool| {
        let wakes = Arc::new(Wakes::default());
        let worker = DeliveryWorker::start(Arc::clone(&pool), MACHINE, wakes.clone())?;
        let first = register(&pool, "first").await?;
        deliver_message(&pool, OWNER, WAITER, Some("first")).await?;
        wait_for_delivery(&pool, &first).await?;
        worker.shutdown().await?;

        let second = register(&pool, "second").await?;
        deliver_message(&pool, OWNER, WAITER, Some("second")).await?;
        assert_eq!(stored(&pool, &second).await?, ("released".into(), false, 0));

        let worker = DeliveryWorker::start(Arc::clone(&pool), MACHINE, wakes.clone())?;
        worker.shutdown().await?;
        // No worker ran when this deadline passed, so the next start gives the wait a new one.
        let lapsed = register(&pool, "lapsed").await?;
        pool.get()
            .await?
            .execute(
                "UPDATE coordination_waits SET expires_at = clock_timestamp() - interval '1 second'
             WHERE id = $1",
                &[&lapsed],
            )
            .await?;
        let worker = DeliveryWorker::start(Arc::clone(&pool), MACHINE, wakes.clone())?;
        wait_for_delivery(&pool, &second).await?;
        let barrier = register(&pool, "after-restart").await?;
        deliver_message(&pool, OWNER, WAITER, Some("after-restart")).await?;
        wait_for_delivery(&pool, &barrier).await?;
        worker.shutdown().await?;
        assert_eq!(stored(&pool, &first).await?, ("released".into(), true, 1));
        assert_eq!(stored(&pool, &second).await?, ("released".into(), true, 1));
        assert_eq!(stored(&pool, &lapsed).await?, ("waiting".into(), false, 0));
        assert_eq!(wakes.count(), 3);
        Ok(())
    })
}

#[test]
fn shutdown_drains_a_committed_wake_without_starting_another() -> Result<()> {
    fixture(async |pool| {
        let dispatcher = Arc::new(PausedWake::default());
        let worker = DeliveryWorker::start(Arc::clone(&pool), MACHINE, dispatcher.clone())?;
        let first = register(&pool, "in-flight").await?;
        deliver_message(&pool, OWNER, WAITER, Some("in-flight")).await?;
        tokio::time::timeout(LIMIT, dispatcher.entered.notified()).await?;
        assert_eq!(stored(&pool, &first).await?.2, 1);

        let pending = register(&pool, "queued").await?;
        deliver_message(&pool, OWNER, WAITER, Some("queued")).await?;
        let mut stop = std::pin::pin!(worker.shutdown());
        let pending_shutdown = std::future::poll_fn(|cx| {
            use std::future::Future;
            std::task::Poll::Ready(stop.as_mut().poll(cx).is_pending())
        })
        .await;
        assert!(
            pending_shutdown,
            "shutdown must wait for the committed wake"
        );
        dispatcher.resume.notify_one();
        tokio::time::timeout(LIMIT, stop).await??;

        assert_eq!(dispatcher.wakes.count(), 1);
        assert_eq!(stored(&pool, &first).await?, ("released".into(), true, 1));
        assert_eq!(
            stored(&pool, &pending).await?,
            ("released".into(), false, 0)
        );
        Ok(())
    })
}

#[test]
fn lost_lease_stops_worker_before_completion_writes_or_wake() -> Result<()> {
    let log = capture_log(verify_lease_loss)?;
    assert!(log.contains("Coordination wait delivery stopped after lease loss"));
    Ok(())
}

fn capture_log(exercise: impl FnOnce() -> Result<()>) -> Result<String> {
    let logs = CapturedLog::default();
    let by_writer = logs.clone();
    let _rebuild_all = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_max_level(tracing::Level::TRACE)
        .with_writer(move || by_writer.clone())
        .finish();
    tracing::subscriber::with_default(subscriber, exercise)?;
    let logs = logs.0.lock().expect("log buffer");
    let text = std::str::from_utf8(&logs)?;
    assert!(!text.contains(KEY_MARKER));
    assert!(!text.contains(MESSAGE_MARKER));
    Ok(text.to_owned())
}

fn verify_lease_loss() -> Result<()> {
    for revoked in [false, true] {
        fixture(async |pool| {
            let wakes = Arc::new(Wakes::default());
            let worker = DeliveryWorker::start(Arc::clone(&pool), MACHINE, wakes.clone())?;
            let first = register(&pool, KEY_MARKER).await?;
            deliver_message(&pool, OWNER, WAITER, Some(KEY_MARKER)).await?;
            wait_for_delivery(&pool, &first).await?;
            wait_for_wakes(&wakes, 1).await?;
            let pending_key = format!("{KEY_MARKER}-fenced");
            let pending = register(&pool, &pending_key).await?;
            if revoked {
                pool.revoke_fence();
            } else {
                pool.get().await?.execute(
                    "UPDATE deployment_runtime SET fencing_epoch = 2 WHERE deployment_token = $1",
                    &[&TOKEN],
                ).await?;
                pool.rebind_fence(WriteFence::new(TOKEN, 2));
            }
            deliver_message(&pool, OWNER, WAITER, Some(&pending_key)).await?;
            tokio::time::timeout(LIMIT, worker.join()).await??;
            assert_eq!(
                stored(&pool, &pending).await?,
                ("released".into(), false, 0)
            );
            assert_eq!(wakes.count(), 1);
            if !revoked {
                let successor = DeliveryWorker::start(Arc::clone(&pool), MACHINE, wakes.clone())?;
                wait_for_delivery(&pool, &pending).await?;
                wait_for_wakes(&wakes, 2).await?;
                successor.shutdown().await?;
                assert_eq!(stored(&pool, &pending).await?, ("released".into(), true, 1));
            }
            Ok(())
        })?;
    }
    Ok(())
}

/// No message, deadline or retry polls the worker here, so only the change of the lease can.
#[test]
fn an_idle_worker_stops_when_its_lease_is_lost_or_replaced() -> Result<()> {
    for revoked in [true, false] {
        fixture(async |pool| {
            let wakes = Arc::new(Wakes::default());
            let worker = DeliveryWorker::start(Arc::clone(&pool), MACHINE, wakes.clone())?;
            let first = register(&pool, "before-idle").await?;
            deliver_message(&pool, OWNER, WAITER, Some("before-idle")).await?;
            wait_for_delivery(&pool, &first).await?;
            // Let the worker finish the delivery and go back to its listener.
            tokio::time::sleep(Duration::from_millis(500)).await;
            if revoked {
                pool.revoke_fence();
            } else {
                pool.rebind_fence(WriteFence::new(TOKEN, 2));
            }
            tokio::time::timeout(LIMIT, worker.join())
                .await
                .map_err(|_| {
                    anyhow::anyhow!("the idle worker kept running, lease revoked: {revoked}")
                })??;
            assert_eq!(wakes.count(), 1);
            Ok(())
        })?;
    }
    Ok(())
}

#[test]
fn live_worker_delivers_deadline_and_status_once() -> Result<()> {
    fixture(async |pool| {
        let wakes = Arc::new(Wakes::default());
        let worker = DeliveryWorker::start(Arc::clone(&pool), MACHINE, wakes.clone())?;
        let barrier = register(&pool, "ready").await?;
        deliver_message(&pool, OWNER, WAITER, Some("ready")).await?;
        wait_for_delivery(&pool, &barrier).await?;

        let deadline =
            register_condition(&pool, WAITER, WaitCondition::Key("deadline"), 0.25).await?;
        let status =
            register_condition(&pool, WAITER, WaitCondition::Statuses(&["paused"]), 900.0).await?;
        pool.get()
            .await?
            .execute(
                "UPDATE sessions SET status = 'paused' WHERE id = $1",
                &[&OWNER],
            )
            .await?;
        wait_for_delivery(&pool, &deadline).await?;
        wait_for_delivery(&pool, &status).await?;
        worker.shutdown().await?;
        assert_eq!(stored(&pool, &deadline).await?, ("timeout".into(), true, 1));
        assert_eq!(
            stored(&pool, &status).await?,
            ("status_matched".into(), true, 1)
        );
        assert_eq!(wakes.count(), 3);
        Ok(())
    })
}

#[test]
fn dispatcher_failure_preserves_durable_receipt_and_keeps_consuming() -> Result<()> {
    let log = capture_log(verify_failed_dispatch)?;
    assert!(log.contains("Live wake failed after the coordination notice was persisted"));
    Ok(())
}

fn verify_failed_dispatch() -> Result<()> {
    fixture(async |pool| {
        let wakes = Arc::new(Wakes::default());
        wakes.fail_next.store(true, Ordering::Relaxed);
        let worker = DeliveryWorker::start(Arc::clone(&pool), MACHINE, wakes.clone())?;
        let failed = register(&pool, KEY_MARKER).await?;
        deliver_message(&pool, OWNER, WAITER, Some(KEY_MARKER)).await?;
        wait_for_delivery(&pool, &failed).await?;
        let next_key = format!("{KEY_MARKER}-next");
        let next = register(&pool, &next_key).await?;
        deliver_message(&pool, OWNER, WAITER, Some(&next_key)).await?;
        wait_for_delivery(&pool, &next).await?;
        worker.shutdown().await?;
        assert_eq!(stored(&pool, &failed).await?, ("released".into(), true, 1));
        assert_eq!(stored(&pool, &next).await?, ("released".into(), true, 1));
        assert_eq!(wakes.count(), 2);
        Ok(())
    })
}

#[test]
fn worker_does_not_deliver_a_wait_for_another_machine() -> Result<()> {
    fixture(async |pool| {
        let other_machine = Uuid::from_u128(9);
        let client = pool.get().await?;
        client
            .execute(
                "INSERT INTO machines (id, owner_user_id) VALUES ($1, $2)",
                &[&other_machine, &USER],
            )
            .await?;
        client
            .execute(
                "UPDATE sessions SET machine_id = $1 WHERE id = $2",
                &[&other_machine, &OTHER],
            )
            .await?;
        drop(client);
        let remote = register_condition(&pool, OTHER, WaitCondition::Key("remote"), 900.0).await?;
        deliver_message(&pool, OWNER, OTHER, Some("remote")).await?;
        let wakes = Arc::new(Wakes::default());
        let worker = DeliveryWorker::start(Arc::clone(&pool), MACHINE, wakes.clone())?;
        let local = register(&pool, "local").await?;
        deliver_message(&pool, OWNER, WAITER, Some("local")).await?;
        wait_for_delivery(&pool, &local).await?;
        worker.shutdown().await?;
        assert_eq!(stored(&pool, &remote).await?, ("released".into(), false, 0));
        assert_eq!(stored(&pool, &local).await?, ("released".into(), true, 1));
        assert_eq!(wakes.count(), 1);
        Ok(())
    })
}
