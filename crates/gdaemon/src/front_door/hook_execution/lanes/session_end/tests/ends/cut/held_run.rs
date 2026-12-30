//! A session end whose run is locked by another transaction (#27453).

use std::time::Instant;

use gobby_core::family::{ConfigEpoch, config_channel};
use gobby_ingress::adapter_execution::{AdapterExecution, AdapterExecutionError};

use super::super::sweep::hook_delivery;
use super::*;

/// `hooks.adapter_timeout` of this row, in seconds.
const LIMIT: f64 = 3.0;
/// A hang guard, far above what the end takes when each of its writes ends at `LIMIT`.
const BOUNDED: Duration = Duration::from_secs(20);
/// Whether a statement of another connection waits for a lock of this one.
const HELD_UP: &str = "SELECT EXISTS (SELECT 1 FROM pg_locks
     WHERE NOT granted AND pg_backend_pid() = ANY (pg_blocking_pids(pid)))";

/// The session's status and the run's settlement commit in one transaction, which locks the run
/// before it writes. The limit ends that wait, and the error keeps the end for a retry.
#[test]
fn an_end_whose_run_is_held_ends_in_time_and_writes_nothing() -> anyhow::Result<()> {
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::WARN)
        .with_test_writer()
        .try_init();
    run(async |fixture| {
        seed_dead_run(&fixture).await?;
        fixture.seed_pane().await?;
        fixture.seed_task(json!([])).await?;
        fixture
            .sql(&format!(
                "UPDATE terminals SET agent_run_id = '{RUN}' WHERE id = '{PANE}';
                 UPDATE agent_runs SET provider = 'claude' WHERE id = '{RUN}'"
            ))
            .await?;
        let mut limited = handles(Arc::clone(&fixture.pool), &fixture.homes);
        limited.config = config_channel(ConfigEpoch {
            revision: 1,
            active_values: Arc::new(serde_json::Map::from_iter([(
                "hooks.adapter_timeout".into(),
                json!(LIMIT),
            )])),
        })
        .1;
        let deliveries = Arc::new(Deliveries::default());
        let (door, mut delivery) = hook_delivery(&fixture, limited, None, &deliveries)?;
        // Later than the guard, so only a limit on the write itself ends the wait.
        delivery.deadline = Instant::now() + BOUNDED * 3;
        let before = fixture.pane().await?;

        let holder = fixture.pool.get().await?;
        holder
            .batch_execute(&format!(
                "BEGIN; SELECT 1 FROM agent_runs WHERE id = '{RUN}' FOR UPDATE"
            ))
            .await?;
        let mut waited = false;
        let ended = tokio::time::timeout(BOUNDED, async {
            let end = door.execute(delivery);
            tokio::pin!(end);
            loop {
                tokio::select! {
                    biased;
                    answer = &mut end => break anyhow::Ok(answer),
                    () = tokio::time::sleep(Duration::from_millis(50)) => {
                        waited = waited || holder.query_one(HELD_UP, &[]).await?.try_get(0)?;
                    }
                }
            }
        })
        .await;
        let left = rows(&fixture).await?;
        let pane = fixture.pane().await?;
        holder.batch_execute("ROLLBACK").await?;
        drop(holder);
        assert!(waited, "guard: the end never reached the held run");
        match ended.context("the end waits on the held run without a limit")?? {
            Err(AdapterExecutionError::Unavailable { message }) => assert_eq!(
                message,
                "seam unavailable: the SessionEnd commit is unbound"
            ),
            other => anyhow::bail!("expected the held end to be refused, got {other:?}"),
        }
        assert_eq!(left["session"]["status"], "active");
        assert_eq!(left["run"]["status"], "running");
        assert_eq!(pane, before, "the held end's pane");
        assert_eq!(deliveries.runs(), Vec::<Uuid>::new());
        Ok(())
    })
}
