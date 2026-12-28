use std::time::Duration;

use anyhow::{Context, Result};
use gobby_core::postgres_pool::PoolSettings;
use gobby_terminals::host::{HostFailure, HostInfo};
use serde_json::{Value, json};

use super::*;
use crate::startup::progress::{HOOK_STEP_FAILED, StartupProgress};
use crate::terminal_tools::tests::with_bound_terminal;

/// The host epoch of the bound terminal's row.
const EPOCH: &str = "fixture-host-epoch";
const PRIVATE: &str = "/private/home/gterm.pid: permission denied";

fn info() -> HostInfo {
    HostInfo {
        pid: 4242,
        epoch: EPOCH.into(),
        version: "fixture".into(),
        adopted: true,
        start_fingerprint: Some(7),
    }
}

fn health(pool: &Arc<Pool>, status: HostStatus, backoff: Duration) -> HostHealth {
    HostHealth {
        status: watch::channel(status).1,
        record: Box::new(move || HostRecord {
            last: Some(info()),
            frame_protocol_version: Some(2),
            capabilities: vec!["spawn".into()],
            spawned: 3,
            backoff,
        }),
        pool: Arc::clone(pool),
    }
}

/// The hub accepts the connection and never answers.
#[tokio::test]
async fn a_silent_hub_omits_the_block_before_health_clients_give_up() -> Result<()> {
    let silent = std::net::TcpListener::bind(("127.0.0.1", 0))?;
    let pool = Arc::new(Pool::build(
        &format!(
            "postgresql://fixture@127.0.0.1:{}/fixture",
            silent.local_addr()?.port()
        ),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-health-test".into(),
            acquire_timeout: Duration::from_secs(30),
        },
    )?);
    let started = std::time::Instant::now();
    let health = health(&pool, HostStatus::Ready(info()), Duration::ZERO);
    assert!(health.snapshot().await.is_none());
    assert!(started.elapsed() < HEALTH_TIMEOUT);
    Ok(())
}

async fn block(health: &HostHealth) -> Result<Value> {
    let snapshot = health.snapshot().await.context("the gterm_host block")?;
    Ok(serde_json::to_value(snapshot)?)
}

#[test]
fn a_ready_host_reports_its_identity_and_its_supervisor_record() -> Result<()> {
    with_bound_terminal(|pool, _| async move {
        let health = health(&pool, HostStatus::Ready(info()), Duration::ZERO);
        assert_eq!(
            block(&health).await?,
            json!({
                "enabled": true,
                "running": true,
                "adopted": true,
                "host_epoch": EPOCH,
                "protocol_version": 1,
                "frame_protocol_version": 2,
                "capabilities": ["spawn"],
                "restart_count": 3,
                "backoff_seconds": 0.0,
                "live_terminals": 1,
                "orphaned_terminals": 0,
                "last_error": null,
                "host_mismatch": null,
                "failure_reason": null,
            })
        );
        Ok(())
    })
}

#[test]
fn an_unavailable_host_reports_a_fixed_reason_without_its_cause() -> Result<()> {
    with_bound_terminal(|pool, _| async move {
        for (failure, error, reason, mismatch) in [
            (
                HostFailure::PostAdoptionIo(PRIVATE.into()),
                "post_adoption_io",
                "other",
                None,
            ),
            (
                HostFailure::Authority(PRIVATE.into()),
                "epoch_authority",
                "other",
                None,
            ),
            (
                HostFailure::GtermMissing,
                "gterm_missing",
                "gterm_missing",
                None,
            ),
            (
                HostFailure::EpochRefused,
                "epoch_refused",
                "epoch_refused",
                Some("epoch_refused"),
            ),
        ] {
            let health = health(
                &pool,
                HostStatus::Unavailable(failure),
                Duration::from_secs(4),
            );
            let body = block(&health).await?;
            assert_eq!(body["running"], false, "{error}");
            assert_eq!(body["host_epoch"], EPOCH, "the lost host stays named");
            assert_eq!(body["backoff_seconds"], 4.0);
            assert_eq!(body["last_error"], error);
            assert_eq!(body["failure_reason"], reason);
            assert_eq!(body["host_mismatch"], json!(mismatch));
            assert!(!body.to_string().contains("/private"), "{body}");
        }
        Ok(())
    })
}

#[test]
fn health_counts_only_the_terminals_of_the_named_host() -> Result<()> {
    with_bound_terminal(|pool, _| async move {
        let client = pool.get().await?;
        for (state, epoch) in [
            ("live", EPOCH),
            ("orphaned", EPOCH),
            ("exited", EPOCH),
            ("live", "another-epoch"),
            ("orphaned", "another-epoch"),
        ] {
            let key = format!("{state}-{epoch}");
            client
                .execute(
                    "INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id,
                       locator, locator_key, host_epoch, rows, cols, project_id)
                     SELECT gen_random_uuid(), backend, ownership, $1::text, $2::text, machine_id,
                       locator, $2::text, $3::text, rows, cols, project_id FROM terminals
                     WHERE spawn_key = 'test-terminal'",
                    &[&state, &key, &epoch],
                )
                .await?;
        }
        let health = health(&pool, HostStatus::Ready(info()), Duration::ZERO);
        let body = block(&health).await?;
        assert_eq!(body["live_terminals"], 2);
        assert_eq!(body["orphaned_terminals"], 1);

        client
            .batch_execute(
                "RESET ROLE; ALTER TABLE terminals RENAME TO terminals_away;
                 SET ROLE gobby_daemon_runtime",
            )
            .await?;
        assert!(
            health.snapshot().await.is_none(),
            "a failed count omits the block"
        );
        Ok(())
    })
}

fn row(startup: &StartupProgress) -> Result<(Value, Value)> {
    let mut body: Value = serde_json::from_slice(&startup.body())?;
    Ok((body["steps_completed"].take(), body["errors"].take()))
}

/// Waits until the mark is as asked; the follower runs beside the test.
async fn marked(degraded: &DegradedServices, wanted: bool) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(5), async {
        while degraded.contains("gterm_host") != wanted {
            tokio::task::yield_now().await;
        }
    })
    .await
    .with_context(|| format!("gterm_host degraded = {wanted}"))
}

#[tokio::test]
async fn the_first_host_outcome_is_the_startup_step_and_the_mark_follows_the_host() -> Result<()> {
    let failure = || HostStatus::Unavailable(HostFailure::PreAdoptionIo(PRIVATE.into()));
    let failed = json!([{"subsystem": "terminal_host", "error": HOOK_STEP_FAILED}]);
    for (first, completed, errors) in [
        (failure(), json!([]), failed),
        (
            HostStatus::Ready(info()),
            json!(["terminal_host"]),
            json!([]),
        ),
    ] {
        let startup = Arc::new(StartupProgress::new());
        let degraded = Arc::new(DegradedServices::default());
        let (status, seen) = watch::channel(HostStatus::Starting);
        let follower = tokio::spawn({
            let (startup, degraded) = (Arc::clone(&startup), Arc::clone(&degraded));
            async move { follow_host(seen, startup.as_ref(), &degraded).await }
        });
        tokio::task::yield_now().await;
        assert_eq!(row(&startup)?, (json!([]), json!([])));

        let ready_first = matches!(first, HostStatus::Ready(_));
        status.send_replace(first);
        if ready_first {
            tokio::time::timeout(Duration::from_secs(5), async {
                while row(&startup)?.0 != completed {
                    tokio::task::yield_now().await;
                }
                anyhow::Ok(())
            })
            .await
            .context("the completed step")??;
        }
        marked(&degraded, !ready_first).await?;
        status.send_replace(HostStatus::Ready(info()));
        marked(&degraded, false).await?;
        status.send_replace(failure());
        marked(&degraded, true).await?;

        assert_eq!(row(&startup)?, (completed, errors), "one step per start");
        drop(status);
        tokio::time::timeout(Duration::from_secs(5), follower).await??;
    }
    Ok(())
}
