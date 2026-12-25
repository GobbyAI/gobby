//! PostgreSQL handoff guard checks against an isolated run database.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use crate::admin_lifecycle::handoff_guard::PgHandoffGuard;
use crate::admin_lifecycle::ports::{GuardRefusal, HandoffGuardPort};
use anyhow::{Result, ensure};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{DbUrlError, check_test_hub, database_url_for_tests};
use serde_json::json;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio::process::Command;
use tokio::time::{Instant, sleep, timeout};
use uuid::Uuid;

use super::super::*;
use super::{AdminRun, ParkedMarkerRead, send};

#[path = "guard_lease_order.rs"]
mod guard_lease_order;

pub(super) const MACHINE: Uuid = Uuid::from_u128(1);
const OTHER_MACHINE: Uuid = Uuid::from_u128(2);
pub(super) const PROJECT: Uuid = Uuid::from_u128(3);
const OWNER: Uuid = Uuid::from_u128(4);
const APPLICATION: &str = "gobby-gdaemon-handoff-guard-fixture";
const LOCK_BLOCKED: &str = "Handoff staging or another shutdown is in progress";
const STAGING_BLOCKED: &str =
    "Daemon shutdown is in progress; retry set_handoff after restart. Nothing was staged.";
const PYTHON_STAGE: &str = r#"
import sys
import psycopg
from psycopg.rows import dict_row
from gobby.sessions.handoff_shutdown import HandoffShutdownBlocked, lock_handoff_staging

with psycopg.connect(sys.argv[1], row_factory=dict_row) as conn:
    try:
        lock_handoff_staging(conn, sys.argv[2])
    except HandoffShutdownBlocked as exc:
        print(exc)
    else:
        print("staging admitted")
"#;

pub(super) async fn run_database() -> Result<Option<RunDatabase>> {
    let url = match database_url_for_tests() {
        Ok(url) => url,
        Err(DbUrlError::Unset) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    ensure!(
        std::env::var("GOBBY_TEST_PROTECT").as_deref() == Ok("1"),
        "handoff tests require the protected test hub"
    );
    tokio::task::spawn_blocking(move || {
        let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
        let identity = schema_identity();
        let run = start_migrated_run_database(
            &guard,
            identity.runner_protocol_version,
            &identity.root_hash,
            |url| {
                let mut client = connect_readwrite_without_grant(url)?;
                SchemaRunner::new(&mut client, "public")?.apply()?;
                Ok(())
            },
        )?;
        let mut client = connect_readwrite_without_grant(run.url())?;
        client.execute(
            "INSERT INTO users (id, email, name, password_hash) \
             VALUES ($1, 'handoff@example.test', 'Fixture', 'fixture')",
            &[&OWNER],
        )?;
        for machine in [MACHINE, OTHER_MACHINE] {
            client.execute(
                "INSERT INTO machines (id, hostname, os, owner_user_id) \
                 VALUES ($1, $2, 'Fixture', $3)",
                &[&machine, &machine.to_string(), &OWNER],
            )?;
        }
        client.execute(
            "INSERT INTO projects (id, name) VALUES ($1, 'Handoff fixture')",
            &[&PROJECT],
        )?;
        Ok(Some(run))
    })
    .await?
}

fn pool(url: &str, application_name: &str) -> Result<Arc<Pool>> {
    Ok(Arc::new(Pool::build(
        url,
        PoolSettings {
            max_size: 4,
            application_name: application_name.into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?))
}

async fn python_stage(run: &RunDatabase, machine: Uuid) -> Result<String> {
    let python = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.venv/bin/python");
    let mut command = Command::new(python);
    let output = timeout(
        Duration::from_secs(15),
        command
            .args(["-c", PYTHON_STAGE, run.url(), &machine.to_string()])
            .kill_on_drop(true)
            .output(),
    )
    .await??;
    ensure!(
        output.status.success(),
        "Python staging check: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8(output.stdout)?.trim().into())
}

async fn seed_pending(
    run: &RunDatabase,
    machine: Uuid,
    seq: i32,
    status: &'static str,
    marker: serde_json::Value,
) -> Result<()> {
    let url = run.url().to_owned();
    tokio::task::spawn_blocking(move || {
        let mut client = connect_readwrite_without_grant(&url)?;
        let mut transaction = client.transaction()?;
        let session = Uuid::new_v4();
        transaction.execute(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status) \
             VALUES ($1, $2, $3, 'codex', $4, $5, $6)",
            &[&session, &session.to_string(), &machine, &PROJECT, &seq, &status],
        )?;
        transaction.execute(
            "INSERT INTO session_variables (session_id, variables) VALUES ($1, $2::text::jsonb)",
            &[
                &session,
                &json!({"set_handoff_pending": marker}).to_string(),
            ],
        )?;
        transaction.commit()?;
        Ok(())
    })
    .await?
}

#[tokio::test]
async fn native_guard_makes_lock_handoff_staging_refuse_with_nothing_staged() -> Result<()> {
    let Some(run) = run_database().await? else {
        return Ok(());
    };
    let guards = PgHandoffGuard::new(pool(run.url(), APPLICATION)?);
    let held = guards
        .try_guard(&MACHINE.to_string())
        .await
        .expect("native guard acquires staging fence");
    assert_eq!(python_stage(&run, MACHINE).await?, STAGING_BLOCKED);
    assert_eq!(python_stage(&run, OTHER_MACHINE).await?, "staging admitted");
    held.release(Instant::now() + Duration::from_millis(250))
        .await
        .expect("guard releases");
    assert_eq!(python_stage(&run, MACHINE).await?, "staging admitted");
    Ok(())
}

#[tokio::test]
async fn staging_in_flight_makes_guard_refuse() -> Result<()> {
    let Some(run) = run_database().await? else {
        return Ok(());
    };
    let pool = pool(run.url(), APPLICATION)?;
    let guards = PgHandoffGuard::new(pool.clone());
    let mut client = pool.get().await?;
    let staging = client.transaction().await?;
    staging
        .query_one(
            "SELECT pg_advisory_xact_lock_shared(hashtextextended($1, 0))",
            &[&format!("gobby:handoff-shutdown:{MACHINE}")],
        )
        .await?;
    assert_eq!(
        guards.try_guard(&MACHINE.to_string()).await.unwrap_err(),
        GuardRefusal::Blocked(LOCK_BLOCKED.into())
    );
    staging.commit().await?;
    seed_pending(
        &run,
        MACHINE,
        7,
        "active",
        json!({"clear_session":false, "attempt_id":"attempt-a", "created_at":"invalid timestamp"}),
    )
    .await?;
    seed_pending(
        &run,
        MACHINE,
        4,
        "active",
        json!({"clear_session":false, "attempt_id":"attempt-b"}),
    )
    .await?;
    seed_pending(
        &run,
        MACHINE,
        6,
        "expired",
        json!({"clear_session":false, "attempt_id":"expired-attempt"}),
    )
    .await?;
    seed_pending(
        &run,
        MACHINE,
        5,
        "deleted",
        json!({"clear_session":false, "attempt_id":"deleted-attempt"}),
    )
    .await?;
    let expected = "Unresolved set_handoff in session(s) Handoff fixture#4 (attempt-b), Handoff fixture#7 (attempt-a). Wait for delivery and get_handoff acknowledgment before stopping the daemon.";
    assert_eq!(
        guards.try_guard(&MACHINE.to_string()).await.unwrap_err(),
        GuardRefusal::Blocked(expected.into())
    );
    Ok(())
}

#[tokio::test]
async fn stale_marker_older_than_30_minutes_is_skipped() -> Result<()> {
    let Some(run) = run_database().await? else {
        return Ok(());
    };
    let guards = PgHandoffGuard::new(pool(run.url(), APPLICATION)?);
    let now = OffsetDateTime::now_utc();
    let old = (now - time::Duration::minutes(31)).format(&Rfc3339)?;
    let now = now.format(&Rfc3339)?;
    seed_pending(
        &run,
        MACHINE,
        1,
        "active",
        json!({"clear_session":false, "created_at": old}),
    )
    .await?;
    seed_pending(
        &run,
        OTHER_MACHINE,
        2,
        "active",
        json!({"clear_session":false, "created_at": now}),
    )
    .await?;
    let held = guards
        .try_guard(&MACHINE.to_string())
        .await
        .expect("local stale marker and remote fresh marker are skipped");
    held.release(Instant::now() + Duration::from_millis(250))
        .await
        .expect("guard releases");
    seed_pending(
        &run,
        MACHINE,
        3,
        "active",
        json!({"clear_session":false, "created_at":old, "dispatch_started_at":now}),
    )
    .await?;
    let expected = "Unresolved set_handoff in session(s) Handoff fixture#3 (unknown attempt). Wait for delivery and get_handoff acknowledgment before stopping the daemon.";
    assert_eq!(
        guards.try_guard(&MACHINE.to_string()).await.unwrap_err(),
        GuardRefusal::Blocked(expected.into())
    );
    Ok(())
}

#[tokio::test]
async fn guard_sets_idle_in_transaction_timeout_off() -> Result<()> {
    let Some(run) = run_database().await? else {
        return Ok(());
    };
    let separator = if run.url().contains('?') { '&' } else { '?' };
    let url = format!(
        "{}{separator}options=-cidle_in_transaction_session_timeout%3D1000ms",
        run.url()
    );
    let connections = pool(&url, APPLICATION)?;
    {
        let client = connections.get().await?;
        let setting: String = client
            .query_one("SHOW idle_in_transaction_session_timeout", &[])
            .await?
            .get(0);
        assert_eq!(
            setting, "1s",
            "fixture must start with a nonzero idle timeout"
        );
    }
    let guards = PgHandoffGuard::new(connections);
    let held = guards
        .try_guard(&MACHINE.to_string())
        .await
        .expect("guard acquires with nonzero default idle timeout");
    sleep(Duration::from_millis(1300)).await;
    assert_eq!(python_stage(&run, MACHINE).await?, STAGING_BLOCKED);
    held.release(Instant::now() + Duration::from_millis(250))
        .await
        .expect("held connection survived idle timeout");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_that_never_starts_rolls_back_and_staging_works() -> Result<()> {
    let Some(run) = run_database().await? else {
        return Ok(());
    };
    use crate::admin_lifecycle::ports::HandoffGuard;
    use futures_util::future::BoxFuture;

    struct ObserveGuard {
        inner: PgHandoffGuard,
        acquired: AtomicBool,
    }
    impl HandoffGuardPort for ObserveGuard {
        fn try_guard(&self, machine_id: &str) -> BoxFuture<'_, Result<HandoffGuard, GuardRefusal>> {
            let acquire = self.inner.try_guard(machine_id);
            Box::pin(async move {
                let held = acquire.await?;
                self.acquired.store(true, Ordering::SeqCst);
                Ok(held)
            })
        }
    }

    let guards = Arc::new(ObserveGuard {
        inner: PgHandoffGuard::new(pool(run.url(), APPLICATION)?),
        acquired: AtomicBool::new(false),
    });
    let (unavailable, requests) = StopControl::new();
    drop(requests);
    let AdminRun {
        home,
        mut supervisor,
        admission,
        door,
        life,
        ..
    } = AdminRun::new(|ports| {
        ports.stop = unavailable.clone();
        ports.machine_id = MACHINE.to_string();
        ports.handoff = guards.clone();
    });
    let status = supervisor.subscribe();
    let ops = supervisor.worker_ops();
    let (exit, observed) = life
        .run(&mut supervisor, async {
            serving_generation(&life, home.path(), 1, &status, &admission, &ops, None)
                .await
                .map_err(|state| anyhow::anyhow!("generation 1 did not open {state}"))?;
            let reply = send(&door, crate::admin_lifecycle::SHUTDOWN_PATH).await;
            ensure!(
                reply.status() == axum::http::StatusCode::SERVICE_UNAVAILABLE,
                "vanished stop receiver answered {}",
                reply.status()
            );
            ensure!(
                guards.acquired.load(Ordering::SeqCst),
                "guard acquisition must succeed before the HTTP StopUnavailable refusal"
            );
            let body = axum::body::to_bytes(reply.into_body(), 64 * 1024).await?;
            let body: Value = serde_json::from_slice(&body)?;
            ensure!(
                body == json!({
                    "status": "unavailable",
                    "backend": {
                        "state": "down",
                        "target": super::peer().to_string(),
                        "admission": admission.snapshot().report(),
                    },
                }),
                "unexpected StopUnavailable body: {body}"
            );
            ensure!(
                !unavailable.in_progress() && unavailable.exit_intent().borrow().is_none(),
                "refused shutdown committed a stop"
            );
            ensure!(
                marker_files(home.path()) == [None, None],
                "refused shutdown wrote a marker"
            );
            ensure!(
                python_stage(&run, MACHINE).await? == "staging admitted",
                "refused shutdown left staging fenced"
            );
            Ok::<_, anyhow::Error>(())
        })
        .await;
    observed?;
    assert_eq!(exit?, SupervisorExit::Stopped);
    Ok(())
}

async fn terminate_guard(run: &RunDatabase) -> Result<()> {
    let url = run.url().to_owned();
    tokio::task::spawn_blocking(move || {
        let mut client = connect_readwrite_without_grant(&url)?;
        let row = client.query_one(
            "SELECT pid FROM pg_stat_activity WHERE datname = current_database() \
             AND application_name = $1 AND state = 'idle in transaction'",
            &[&APPLICATION],
        )?;
        let pid: i32 = row.get(0);
        let terminated: bool = client
            .query_one("SELECT pg_terminate_backend($1)", &[&pid])?
            .get(0);
        ensure!(terminated, "fixture guard backend {pid} was not terminated");
        Ok(())
    })
    .await?
}

async fn staging_admitted(pool: &Pool) -> Result<bool> {
    let mut client = pool.get().await?;
    let transaction = client.transaction().await?;
    let row = transaction
        .query_one(
            "SELECT pg_try_advisory_xact_lock_shared(hashtextextended($1, 0))",
            &[&format!("gobby:handoff-shutdown:{MACHINE}")],
        )
        .await?;
    transaction.commit().await?;
    Ok(row.get(0))
}

struct RestartGuardProbe {
    inner: PgHandoffGuard,
    outcome: Mutex<Option<Result<(), String>>>,
}

impl HandoffGuardPort for RestartGuardProbe {
    fn try_guard(
        &self,
        machine_id: &str,
    ) -> futures_util::future::BoxFuture<
        '_,
        Result<crate::admin_lifecycle::ports::HandoffGuard, GuardRefusal>,
    > {
        let acquire = self.inner.try_guard(machine_id);
        Box::pin(async move {
            let result = acquire.await;
            *self.outcome.lock().unwrap() = Some(
                result
                    .as_ref()
                    .map(|_| ())
                    .map_err(|error| format!("{error:?}")),
            );
            result
        })
    }
}

async fn restart_with_guard(kill_connection: bool) -> Result<()> {
    let Some(run) = run_database().await? else {
        return Ok(());
    };
    let guard = Arc::new(RestartGuardProbe {
        inner: PgHandoffGuard::new(pool(run.url(), APPLICATION)?),
        outcome: Mutex::new(None),
    });
    let probe_pool = pool(run.url(), "gobby-gdaemon-guard-probe")?;
    let lines = logs();
    let past_warnings = lines.warned("handoff guard lost before release").len();
    let AdminRun {
        home,
        mut supervisor,
        admission,
        door,
        life,
        ..
    } = AdminRun::with_worker(
        json!({"periodic_groups": [FREE_A, FREE_B], "on_sigterm": {"exit_after_ms": 2000}}),
        |ports| {
            ports.machine_id = MACHINE.to_string();
            ports.handoff = guard.clone();
        },
    );
    let ParkedMarkerRead { held, parked } = ParkedMarkerRead::install(&mut supervisor);
    let status = supervisor.subscribe();
    let ops = supervisor.worker_ops();
    let (exit, observed) = life
        .run(&mut supervisor, async {
            let result = async {
                let (old_pid, _) = serving_generation(&life, home.path(), 1, &status, &admission, &ops, None)
                    .await
                    .map_err(|state| anyhow::anyhow!("generation 1 did not open {state}"))?;
                let response = send(&door, crate::admin_lifecycle::RESTART_PATH).await;
                let observed_guard = guard.outcome.lock().unwrap().clone()
                    .ok_or_else(|| anyhow::anyhow!("restart did not reach the PostgreSQL guard port"))?;
                ensure!(
                    response.status() == axum::http::StatusCode::OK,
                    "native guard must admit restart, got {}; PostgreSQL guard returned {observed_guard:?}",
                    response.status()
                );
                ensure!(observed_guard.is_ok(), "restart admitted without acquiring the PostgreSQL guard");
                ensure!(
                    life.wait(SPAWN_WAIT, || sigterm_of(home.path(), 1).is_some())
                        .await,
                    "worker did not receive SIGTERM"
                );
                ensure!(
                    !staging_admitted(&probe_pool).await?,
                    "guard must keep staging fenced during worker drain"
                );
                if kill_connection {
                    terminate_guard(&run).await?;
                }
                timeout(SPAWN_WAIT, parked.notified()).await?;
                ensure!(
                    python_stage(&run, MACHINE).await? == "staging admitted",
                    "W4 must release the guard before W5"
                );
                held.send_replace(false);
                serving_generation(&life, home.path(), 2, &status, &admission, &ops, Some(old_pid))
                    .await
                    .map_err(|state| anyhow::anyhow!("successor did not open {state}"))?;
                Ok::<_, anyhow::Error>(())
            }
            .await;
            held.send_replace(false);
            result
        })
        .await;
    observed?;
    assert_eq!(exit?, SupervisorExit::Stopped);
    let warnings = lines.warned("handoff guard lost before release");
    assert_eq!(warnings.len() - past_warnings, usize::from(kill_connection));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restart_releases_guard_after_old_worker_exits() -> Result<()> {
    restart_with_guard(false).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn guard_connection_killed_mid_stop_logs_lost() -> Result<()> {
    restart_with_guard(true).await
}
