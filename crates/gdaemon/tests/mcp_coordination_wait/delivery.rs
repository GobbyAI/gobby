use std::sync::Mutex;

use gobby_agents::messaging::{Message, WakeDispatcher, WakeOutcome};
use gobby_core::domain_error::DomainError;
use gobby_core::route_family::BoxFut;
use gobby_daemon::coordination_wait::DeliveryWorker;

use super::*;

const LIMIT: Duration = Duration::from_secs(10);

#[derive(Default)]
struct Wakes(Mutex<Vec<Uuid>>);

impl WakeDispatcher for Wakes {
    fn dispatch<'a>(
        &'a self,
        messages: &'a [Message],
    ) -> BoxFut<'a, Result<Vec<WakeOutcome>, DomainError>> {
        Box::pin(async move {
            self.0
                .lock()
                .expect("wakes")
                .extend(messages.iter().map(|message| message.id));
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

async fn register(registry: &ToolRegistry, key: &str) -> Value {
    call(
        registry,
        WAIT,
        caller(WAITER),
        json!({"owner_session": OWNER, "coordination_key": key}),
    )
    .await
}

async fn wait_for_delivery(pool: &Pool, id: &str) -> Result<()> {
    let client = pool.get().await?;
    tokio::time::timeout(LIMIT, async {
        loop {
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
            tokio::task::yield_now().await;
        }
    })
    .await??;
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
        let registry = registry(Arc::clone(&pool), true)?;
        let wakes = Arc::new(Wakes::default());
        let worker = DeliveryWorker::start(Arc::clone(&pool), MACHINE, wakes.clone())?;
        let first = register(&registry, "first").await;
        deliver_message(&pool, OWNER, WAITER, Some("first")).await?;
        wait_for_delivery(&pool, wait_id(&first)).await?;
        worker.shutdown().await?;

        let second = register(&registry, "second").await;
        let second = wait_id(&second);
        deliver_message(&pool, OWNER, WAITER, Some("second")).await?;
        assert_eq!(stored(&pool, second).await?, ("released".into(), false, 0));

        let worker = DeliveryWorker::start(Arc::clone(&pool), MACHINE, wakes.clone())?;
        let expired = register(&registry, "expired").await;
        let expired = wait_id(&expired);
        pool.get()
            .await?
            .execute(
                "UPDATE coordination_waits SET expires_at = clock_timestamp() - interval '1 second'
             WHERE id = $1",
                &[&expired],
            )
            .await?;
        worker.shutdown().await?;
        let worker = DeliveryWorker::start(Arc::clone(&pool), MACHINE, wakes.clone())?;
        wait_for_delivery(&pool, second).await?;
        wait_for_delivery(&pool, expired).await?;
        worker.shutdown().await?;
        assert_eq!(
            stored(&pool, wait_id(&first)).await?,
            ("released".into(), true, 1)
        );
        assert_eq!(stored(&pool, second).await?, ("released".into(), true, 1));
        assert_eq!(stored(&pool, expired).await?, ("timeout".into(), true, 1));
        assert_eq!(wakes.0.lock().expect("wakes").len(), 3);
        Ok(())
    })
}

#[test]
fn lost_lease_stops_worker_before_completion_writes_or_wake() -> Result<()> {
    for revoked in [false, true] {
        fixture(async |pool| {
            let registry = registry(Arc::clone(&pool), true)?;
            let wakes = Arc::new(Wakes::default());
            let worker = DeliveryWorker::start(Arc::clone(&pool), MACHINE, wakes.clone())?;
            let first = register(&registry, "barrier").await;
            deliver_message(&pool, OWNER, WAITER, Some("barrier")).await?;
            wait_for_delivery(&pool, wait_id(&first)).await?;
            let pending = register(&registry, "fenced").await;
            let pending = wait_id(&pending);
            if revoked {
                pool.revoke_fence();
            } else {
                pool.get().await?.execute(
                    "UPDATE deployment_runtime SET fencing_epoch = 2 WHERE deployment_token = $1",
                    &[&TOKEN],
                ).await?;
                pool.rebind_fence(WriteFence::new(TOKEN, 2));
            }
            deliver_message(&pool, OWNER, WAITER, Some("fenced")).await?;
            tokio::time::timeout(LIMIT, worker.join()).await??;
            assert_eq!(stored(&pool, pending).await?, ("released".into(), false, 0));
            assert_eq!(wakes.0.lock().expect("wakes").len(), 1);
            Ok(())
        })?;
    }
    Ok(())
}
