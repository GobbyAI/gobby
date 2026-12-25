use std::time::Duration;

use anyhow::{Context, Result, ensure};
use gobby_core::postgres_pool::{Pool, Transaction};
use gobby_core::session_variables::SessionVariableMutation;
use gobby_sessions::hook_rows::HookMutationScope;
use gobby_sessions::variables::StepInstanceMutation;
use tokio::sync::oneshot;
use uuid::Uuid;

use super::super::tests::with_step_lock_lanes;
use super::{LaneEnd, WakeBinding};

const BUDGET: Duration = Duration::from_secs(15);

fn owner(session: Uuid, scope: HookMutationScope) -> WakeBinding<'static> {
    WakeBinding {
        session,
        scope,
        source: "claude",
        external_id: "end-lane-live",
    }
}

async fn backend(tx: &Transaction<'_>) -> Result<i32> {
    Ok(tx.query_one("SELECT pg_backend_pid()", &[]).await?.get(0))
}

async fn waiter(tx: &Transaction<'_>, blockers: &[i32], excluded: &[i32]) -> Result<i32> {
    tokio::time::timeout(BUDGET, async {
        loop {
            if let Some(row) = tx
                .query_opt(
                    "SELECT pid FROM pg_locks
                     WHERE NOT granted AND pid <> ALL($2::integer[])
                     AND pg_blocking_pids(pid) && $1::integer[]
                     ORDER BY pid LIMIT 1",
                    &[&blockers, &excluded],
                )
                .await?
            {
                return Ok(row.get(0));
            }
            // test-quality: allow SLEEP_IN_TEST -- bounded poll for catalog-confirmed lock waits
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .context("waiting for the fixture backend to block")?
}

async fn seed_step(pool: &Pool, session: Uuid) -> Result<()> {
    pool.transaction(None, async |tx| {
        tx.execute(
            "INSERT INTO agent_step_instances (id, session_id, agent_name, snapshot_json)
             VALUES (gen_random_uuid(), $1, 'end-lock-fixture', '{}'::jsonb)",
            &[&session],
        )
        .await?;
        Ok(())
    })
    .await
}

async fn step_count(pool: &Pool, session: Uuid) -> Result<i64> {
    pool.read_snapshot(async |tx| {
        Ok(tx
            .query_one(
                "SELECT count(*) FROM agent_step_instances WHERE session_id = $1",
                &[&session],
            )
            .await?
            .get(0))
    })
    .await
}

// Hold the activation transaction at the same lock boundary as commit_activation_with_binding.
// The fixture writes no activation data, so the row left by cleanup can be checked independently.
async fn activation_row(tx: &Transaction<'_>, session: Uuid) -> Result<()> {
    tx.acquire_lock(&SessionVariableMutation {
        session_id: session,
    })
    .await?;
    tx.query_one(
        "SELECT id FROM sessions WHERE id = $1 FOR NO KEY UPDATE",
        &[&session],
    )
    .await?;
    Ok(())
}

fn sqlstate(error: &anyhow::Error) -> Option<&str> {
    error.chain().find_map(|cause| {
        cause
            .downcast_ref::<tokio_postgres::Error>()
            .and_then(tokio_postgres::Error::code)
            .map(tokio_postgres::error::SqlState::code)
    })
}

fn completed(cleanup: Result<()>, activation: Result<()>) {
    let cleanup_code = cleanup.as_ref().err().and_then(sqlstate);
    let activation_code = activation.as_ref().err().and_then(sqlstate);
    assert!(
        cleanup.is_ok() && activation.is_ok(),
        "cleanup and activation must finish (cleanup SQLSTATE {cleanup_code:?}, activation SQLSTATE {activation_code:?})"
    );
}

async fn activation_first(pool: &Pool, lane: &LaneEnd, owner: WakeBinding<'_>) -> Result<()> {
    let session = owner.session;
    let (ready_tx, ready_rx) = oneshot::channel();
    let (proceed_tx, proceed_rx) = oneshot::channel();
    let step = StepInstanceMutation::new(session);
    let activation = pool.transaction(Some(&step), async |tx| -> Result<()> {
        let pid = backend(tx).await?;
        ready_tx
            .send(pid)
            .map_err(|_| anyhow::anyhow!("no fixture monitor"))?;
        proceed_rx.await?;
        activation_row(tx, session).await
    });
    let cleanup = async {
        let activation_pid = ready_rx.await?;
        let inspect = async {
            let cleanup_pid = pool
                .read_snapshot(async |tx| waiter(tx, &[activation_pid], &[]).await)
                .await?;
            ensure!(
                cleanup_pid != activation_pid,
                "distinct cleanup and activation backends"
            );
            proceed_tx
                .send(())
                .ok()
                .context("activation must still wait")
        };
        let (cleanup, waited) = tokio::join!(lane.delete_step_instances(owner), inspect);
        waited?;
        Ok::<_, anyhow::Error>(cleanup)
    };
    let (activation, cleanup) =
        tokio::time::timeout(BUDGET * 2, async { tokio::join!(activation, cleanup) }).await?;
    completed(cleanup?, activation);
    Ok(())
}

async fn cleanup_first(pool: &Pool, lane: &LaneEnd, owner: WakeBinding<'_>) -> Result<()> {
    let session = owner.session;
    let (start_tx, start_rx) = oneshot::channel();
    let (activation_tx, activation_rx) = oneshot::channel();
    let gate = pool.transaction(None, async |tx| -> Result<()> {
        let gate_pid = backend(tx).await?;
        tx.query_one(
            "SELECT id FROM sessions WHERE id = $1 FOR UPDATE",
            &[&session],
        )
        .await?;
        start_tx
            .send(())
            .ok()
            .context("cleanup must still wait to start")?;
        let cleanup_pid = waiter(tx, &[gate_pid], &[]).await?;
        activation_tx
            .send(())
            .ok()
            .context("activation must still wait to start")?;
        let activation_pid = waiter(tx, &[gate_pid, cleanup_pid], &[cleanup_pid]).await?;
        ensure!(
            activation_pid != cleanup_pid,
            "distinct cleanup and activation backends"
        );
        Ok(())
    });
    let cleanup = async {
        start_rx.await?;
        lane.delete_step_instances(owner).await
    };
    let activation = async {
        activation_rx.await?;
        pool.transaction(Some(&StepInstanceMutation::new(session)), async |tx| {
            activation_row(tx, session).await
        })
        .await
    };
    let (gate, cleanup, activation) = tokio::time::timeout(BUDGET * 2, async {
        tokio::join!(gate, cleanup, activation)
    })
    .await?;
    gate?;
    completed(cleanup, activation);
    Ok(())
}

#[test]
fn session_end_and_activation_finish_when_activation_starts_first() -> Result<()> {
    with_step_lock_lanes(async |pool, lane, session, scope| {
        seed_step(&pool, session).await?;
        activation_first(&pool, &lane, owner(session, scope)).await?;
        assert_eq!(step_count(&pool, session).await?, 0);
        Ok(())
    })
}

#[test]
fn session_end_and_activation_finish_when_cleanup_starts_first() -> Result<()> {
    with_step_lock_lanes(async |pool, lane, session, scope| {
        seed_step(&pool, session).await?;
        cleanup_first(&pool, &lane, owner(session, scope)).await?;
        assert_eq!(step_count(&pool, session).await?, 0);
        Ok(())
    })
}

#[test]
fn session_end_keeps_step_instances_when_scope_is_refused() -> Result<()> {
    with_step_lock_lanes(async |pool, lane, session, scope| {
        seed_step(&pool, session).await?;
        let mut wrong = owner(session, scope);
        wrong.scope.project_id = Uuid::nil();
        let error = lane
            .delete_step_instances(wrong)
            .await
            .expect_err("scope must be checked");
        assert_eq!(
            error.to_string(),
            "the session is outside the admitted scope"
        );
        assert_eq!(step_count(&pool, session).await?, 1);
        Ok(())
    })
}
