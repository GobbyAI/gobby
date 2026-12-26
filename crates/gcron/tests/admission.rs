#![allow(dead_code)]

mod support;

use std::process::Command;

use anyhow::{Context, Result, ensure};
use chrono::TimeDelta;
use gobby_cron::admission::{AdmissionOwner, ManualAdmission, admit_manual, admit_scheduled};
use gobby_cron::jobs::{JobPatch, Jobs};
use gobby_cron::model::RunStatus;
use gobby_cron::runs::Runs;
use serde_json::{Map, json};
use support::{TestDb, fixed_now, seed_job};
use tokio_postgres::Client;
use uuid::Uuid;

async fn owners(db: &Client) -> Result<[AdmissionOwner; 2]> {
    let user = Uuid::new_v4();
    let owner = || AdmissionOwner {
        machine_id: Uuid::new_v4(),
        scheduler_owner: Uuid::new_v4(),
        max_concurrent_jobs: 1,
    };
    let owners = [owner(), owner()];
    db.execute(
        "INSERT INTO users (id, email, name, password_hash)
         VALUES ($1, 'admission@example.invalid', 'Cron admission', 'fixture')",
        &[&user],
    )
    .await?;
    db.execute(
        "INSERT INTO machines (id, owner_user_id) VALUES ($1, $3), ($2, $3)",
        &[&owners[0].machine_id, &owners[1].machine_id, &user],
    )
    .await?;
    Ok(owners)
}

async fn job(fixture: &TestDb, name: &str) -> Result<Uuid> {
    let id = Uuid::new_v4();
    seed_job(
        &fixture.client,
        id,
        fixture.project,
        name,
        false,
        fixed_now(),
    )
    .await?;
    Ok(id)
}

async fn blocked_by(db: &Client, application: Option<&str>, blocker: i32) -> Result<()> {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let blocked: bool = db
            .query_one(
                "SELECT EXISTS (
               SELECT 1 FROM pg_stat_activity
               WHERE datname = current_database()
                 AND ($1::text IS NULL OR application_name = $1)
                 AND $2 = ANY(pg_blocking_pids(pid))
             )",
                &[&application, &blocker],
            )
            .await?
            .get(0);
        if blocked {
            return Ok(());
        }
        anyhow::ensure!(
            tokio::time::Instant::now() < deadline,
            "connection did not queue on the lock"
        );
        tokio::task::yield_now().await;
    }
}

async fn backend_pid(db: &Client) -> Result<i32> {
    Ok(db.query_one("SELECT pg_backend_pid()", &[]).await?.get(0))
}

async fn seed_run(db: &Client, id: Uuid, owner: AdmissionOwner, state: &str) -> Result<()> {
    db.execute(
        "INSERT INTO cron_runs (id, cron_job_id, machine_id, status, scheduler_owner, triggered_at)
         VALUES ($1, $2, $3, $4, $5, $6)",
        &[
            &Uuid::new_v4(),
            &id,
            &owner.machine_id,
            &state,
            &owner.scheduler_owner.to_string(),
            &fixed_now(),
        ],
    )
    .await?;
    Ok(())
}

#[tokio::test]
async fn scheduled_claim_is_atomic_and_interoperable() -> Result<()> {
    let Some(fixture) = TestDb::open().await? else {
        return Ok(());
    };
    let [mut local, mut remote] = owners(&fixture.client).await?;
    local.max_concurrent_jobs = 2;
    remote.max_concurrent_jobs = 2;
    let mut first = fixture.connect().await?;
    let second = fixture.pool.clone();
    let project = fixture.project;
    let now = fixed_now();
    let id = job(&fixture, "due-race").await?;
    let (first_run, second_run) = tokio::join!(
        admit_scheduled(&fixture.pool, project, id, now, local, now),
        admit_scheduled(&second, project, id, now, remote, now),
    );
    let (first_run, second_run) = (first_run?, second_run?);
    assert_ne!(first_run.is_some(), second_run.is_some(), "one due winner");
    let winner = first_run.or(second_run).context("due winner")?;
    assert_eq!(winner.status, RunStatus::Running);
    assert_eq!(winner.started_at, Some(now));
    assert_eq!(
        Runs::list(&first, project, id, None, None)
            .await?
            .items
            .len(),
        1
    );
    let current = Jobs::get(&first, project, &id.to_string())
        .await?
        .context("job")?;
    assert_eq!(current.next_run_at, Some(now + TimeDelta::seconds(90)));

    let contested = job(&fixture, "python-manual-race").await?;
    let insert_failure = job(&fixture, "insert-fails").await?;
    let missing_machine = AdmissionOwner {
        machine_id: Uuid::new_v4(),
        ..local
    };
    assert!(
        admit_scheduled(
            &fixture.pool,
            project,
            insert_failure,
            now,
            missing_machine,
            now
        )
        .await
        .is_err()
    );
    let current = Jobs::get(&first, project, &insert_failure.to_string())
        .await?
        .context("job")?;
    assert_eq!(
        current.next_run_at,
        Some(now),
        "failed insert rolled back the due claim"
    );

    let dsn = fixture.url().to_owned();
    let blocker = backend_pid(&first).await?;
    let guard = first.transaction().await?;
    guard
        .query_one(
            "SELECT pg_advisory_xact_lock(hashtext('cron_run_admission'))",
            &[],
        )
        .await?;
    let mut python = tokio::task::spawn_blocking(move || -> Result<()> {
        let child = Command::new("uv")
            .args(["run", "--no-sync", "python", "-c", PYTHON_MANUAL])
            .current_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."))
            .env("GOBBY_TEST_PROTECT", "1")
            .env("DATABASE_URL", dsn)
            .args([
                contested.to_string(),
                local.machine_id.to_string(),
                local.scheduler_owner.to_string(),
            ])
            .output()?;
        ensure!(
            child.status.success(),
            "Python manual admission failed: {}",
            String::from_utf8_lossy(&child.stderr)
        );
        Ok(())
    });
    tokio::select! {
        result = &mut python => panic!("Python did not queue on the admission lock: {result:?}"),
        result = blocked_by(&fixture.client, None, blocker) => result?,
    }
    let mut native = tokio::spawn(async move {
        admit_scheduled(&second, project, contested, now, remote, now).await
    });
    tokio::select! {
        result = &mut native => panic!("native admission did not queue on the Python-compatible lock: {result:?}"),
        result = blocked_by(&fixture.client, Some("gobby-gdaemon-cron-test"), blocker) => result?,
    }
    guard.commit().await?;
    python.await??;
    assert!(
        native.await??.is_none(),
        "Python admission owns the active slot"
    );
    let current = Jobs::get(&first, project, &contested.to_string())
        .await?
        .context("job")?;
    assert_eq!(
        current.next_run_at,
        Some(now),
        "losing insert rolled back the due claim"
    );
    let history = Runs::list(&first, project, contested, None, None)
        .await?
        .items;
    assert_eq!(history.len(), 1);
    assert_eq!(
        history[0].scheduler_owner,
        Some(local.scheduler_owner.to_string())
    );
    assert_eq!(history[0].status, RunStatus::Pending);
    Ok(())
}

const PYTHON_MANUAL: &str = r#"
import os
import sys

from gobby.storage.cron import CronJobStorage
from gobby.storage.hub.postgres import PostgresHubDatabase

job_id, machine_id, owner = sys.argv[1:]
database = PostgresHubDatabase(os.environ["DATABASE_URL"])
try:
    run, _, active = CronJobStorage(database).create_run_if_admitted(
        job_id, machine_id=machine_id, max_concurrent_jobs=2, scheduler_owner=owner
    )
    assert run is not None and not active
finally:
    database.close()
"#;

#[tokio::test]
async fn manual_active_conflict_precedes_capacity() -> Result<()> {
    let Some(fixture) = TestDb::open().await? else {
        return Ok(());
    };
    let [local, remote] = owners(&fixture.client).await?;
    let db = fixture.connect().await?;
    let now = fixed_now();
    let active = job(&fixture, "foreign-active").await?;
    let pending = job(&fixture, "local-pending").await?;
    let idle = job(&fixture, "idle").await?;
    seed_run(&db, active, remote, "running").await?;
    seed_run(&db, pending, local, "pending").await?;
    let project = fixture.project;
    assert!(matches!(
        admit_manual(&fixture.pool, project, active, local, now).await?,
        ManualAdmission::Active
    ));
    assert!(matches!(
        admit_manual(&fixture.pool, project, idle, local, now).await?,
        ManualAdmission::AtCapacity {
            running: 1,
            maximum: 1
        }
    ));
    assert_eq!(Runs::count_running(&db, local.machine_id).await?, 1);
    assert!(
        admit_scheduled(&fixture.pool, project, idle, now, local, now)
            .await?
            .is_none()
    );
    let current = Jobs::get(&db, project, &idle.to_string())
        .await?
        .context("job")?;
    assert_eq!(current.next_run_at, Some(now));
    assert!(matches!(
        admit_manual(&fixture.pool, project, Uuid::new_v4(), local, now).await?,
        ManualAdmission::Missing
    ));
    assert!(matches!(
        admit_manual(&fixture.pool, fixture.other_project, active, local, now).await?,
        ManualAdmission::Missing
    ));
    Ok(())
}

#[tokio::test]
async fn schedule_edit_and_admission_share_consistent_row_order() -> Result<()> {
    let Some(fixture) = TestDb::open().await? else {
        return Ok(());
    };
    let [local, _] = owners(&fixture.client).await?;
    let id = job(&fixture, "edited-before-admission").await?;
    let now = fixed_now();
    let newer = now + TimeDelta::seconds(120);
    let project = fixture.project;
    let mut edit = fixture.connect().await?;
    let runner = fixture.pool.clone();
    let blocker = backend_pid(&edit).await?;
    let edit_tx = edit.transaction().await?;
    edit_tx
        .execute(
            "UPDATE cron_jobs SET interval_seconds = 120, next_run_at = $2 WHERE id = $1",
            &[&id, &newer],
        )
        .await?;

    let mut claim =
        tokio::spawn(async move { admit_scheduled(&runner, project, id, now, local, now).await });
    tokio::select! {
        result = &mut claim => panic!("stale admission finished before the schedule edit: {result:?}"),
        result = blocked_by(&fixture.client, Some("gobby-gdaemon-cron-test"), blocker) => result?,
    }
    edit_tx.commit().await?;
    assert!(claim.await??.is_none());
    let current = Jobs::get(&edit, project, &id.to_string())
        .await?
        .context("job")?;
    assert_eq!(current.interval_seconds, Some(120));
    assert_eq!(current.next_run_at, Some(newer));
    assert!(
        Runs::list(&edit, project, id, None, None)
            .await?
            .items
            .is_empty()
    );
    Ok(())
}

#[tokio::test]
async fn manual_admission_preserves_schedule() -> Result<()> {
    let Some(fixture) = TestDb::open().await? else {
        return Ok(());
    };
    let [local, remote] = owners(&fixture.client).await?;
    let id = job(&fixture, "manual-on-disabled-job").await?;
    let old_child = job(&fixture, "dispatched-does-not-fill-slot").await?;
    let foreign = job(&fixture, "foreign-does-not-fill-slot").await?;
    let retired = job(&fixture, "gobby:codewiki-nightly:fixture").await?;
    let now = fixed_now();
    let project = fixture.project;
    let db = fixture.connect().await?;
    let mut changes = Map::new();
    changes.insert("enabled".to_string(), json!(false));
    let original = Jobs::patch(&fixture.pool, project, id, JobPatch(changes), now).await?;
    seed_run(&db, old_child, local, "dispatched").await?;
    seed_run(&db, foreign, remote, "running").await?;
    assert!(matches!(
        admit_manual(&fixture.pool, project, retired, local, now).await?,
        ManualAdmission::Retired { .. }
    ));
    let decision = admit_manual(&fixture.pool, project, id, local, now).await?;
    let ManualAdmission::Admitted(claim) = decision else {
        panic!("manual run should admit with only foreign or dispatched work: {decision:?}");
    };
    let run = claim.run;
    assert_eq!(run.status, RunStatus::Pending);
    assert_eq!(run.started_at, None);
    assert_eq!(run.machine_id, local.machine_id.to_string());
    assert_eq!(run.scheduler_owner, Some(local.scheduler_owner.to_string()));
    let current = Jobs::get(&db, project, &id.to_string())
        .await?
        .context("job")?;
    assert_eq!(
        serde_json::to_value(current)?,
        serde_json::to_value(original)?
    );
    assert_eq!(Runs::count_running(&db, local.machine_id).await?, 1);
    db.batch_execute("ALTER TABLE cron_runs RENAME TO hidden_cron_runs")
        .await?;
    assert!(Runs::count_running(&db, local.machine_id).await.is_err());
    Ok(())
}
