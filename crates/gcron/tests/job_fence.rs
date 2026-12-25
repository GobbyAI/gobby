#![allow(dead_code)]

#[path = "support/http.rs"]
mod http;
mod support;

use anyhow::{Context, Result};
use gobby_core::admission::{AgentClaims, Caller};
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::write_fence::WriteFence;
use gobby_cron::runs::Runs;
use gobby_cron::scheduler::{RunOutcome, Scheduler, SchedulerConfig};
use gobby_cron::{family::CronFamily, mcp};
use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;
use support::{TestDb, fixed_now, seed_job};
use uuid::Uuid;

async fn rotate(db: &TestDb) -> Result<()> {
    assert_eq!(
        db.client
            .execute(
                "UPDATE deployment_runtime SET fencing_epoch = 2
                 WHERE deployment_token = 'cron-job-fence'",
                &[],
            )
            .await?,
        1
    );
    Ok(())
}

async fn snapshot(db: &TestDb) -> Result<Value> {
    Ok(db
        .client
        .query_one(
            "SELECT jsonb_build_object(
                 'jobs', (SELECT jsonb_agg(to_jsonb(j) ORDER BY id) FROM cron_jobs j),
                 'runs', (SELECT jsonb_agg(to_jsonb(r) ORDER BY id) FROM cron_runs r)
             )",
            &[],
        )
        .await?
        .get(0))
}

fn refused<T>(result: &Result<T, DomainError>) -> bool {
    matches!(result, Err(error) if error.class() == DomainErrorClass::Conflict
        && error.detail().is_some_and(|detail| detail["code"] == "stale_epoch"))
}

fn unavailable<T>(result: &Result<T, DomainError>) -> bool {
    matches!(result, Err(error) if error.class() == DomainErrorClass::Unavailable
        && error.detail().is_some_and(|detail| detail["code"] == "cron_scheduler_unavailable"))
}

#[tokio::test]
async fn http_job_writes_refuse_rotated_epoch() -> Result<()> {
    let mut escaped = Vec::new();
    for name in [
        "create_cron_shell",
        "update_name",
        "toggle_disable",
        "delete_existing",
    ] {
        let db = TestDb::open()
            .await?
            .context("requires isolated test hub")?;
        let case = http::Case::http(name)?;
        case.seed(&db).await?;
        let before = snapshot(&db).await?;
        let pool = Arc::clone(&db.pool);
        rotate(&db).await?;
        let family = CronFamily::with_pool(pool);
        let reply = http::send(&family, case.request()?).await?;
        let changed = snapshot(&db).await? != before;
        if reply.status != axum::http::StatusCode::SERVICE_UNAVAILABLE
            || reply.json()?["detail"]["code"] != "cron_scheduler_unavailable"
            || changed
        {
            escaped.push((name, reply.status, changed));
        }
        drop(family);
        db.close().await?;
    }
    assert!(
        escaped.is_empty(),
        "HTTP writes after epoch rotation: {escaped:?}"
    );
    Ok(())
}

#[tokio::test]
async fn mcp_job_writes_refuse_rotated_epoch() -> Result<()> {
    let mut escaped = Vec::new();
    for name in [
        "create_shell",
        "update_name",
        "update_non_shell_token_caller",
        "toggle_job",
        "delete_job",
    ] {
        let db = TestDb::open()
            .await?
            .context("requires isolated test hub")?;
        let case = http::Case::load(format!("catalog_cron_mcp_{name}"))?;
        case.seed(&db).await?;
        let before = snapshot(&db).await?;
        let caller = if name == "update_non_shell_token_caller" {
            Caller::Agent(AgentClaims {
                kind: "session".into(),
                session_id: Uuid::new_v4().to_string(),
                project_id: case.project.to_string(),
                machine_id: http::MACHINE.to_string(),
                agent_run_id: None,
                managed_execution_id: None,
                iat: 0,
                exp: i64::MAX,
            })
        } else {
            Caller::BreakGlass
        };
        let pool = Arc::clone(&db.pool);
        rotate(&db).await?;
        let invocation = &case.fixture["invocation"];
        let read = mcp::call(
            &pool,
            case.project,
            &caller,
            "list_cron_jobs",
            &serde_json::json!({}),
        )
        .await?;
        assert_eq!(read["success"], true);
        if name == "update_non_shell_token_caller" {
            let denied = mcp::call(
                &pool,
                case.project,
                &caller,
                "delete_cron_job",
                &invocation["arguments"],
            )
            .await
            .expect_err("agent deletion is forbidden");
            assert_eq!(denied.class(), DomainErrorClass::Forbidden);
        }
        let result = mcp::call(
            &pool,
            case.project,
            &caller,
            invocation["tool"].as_str().context("recorded tool")?,
            &invocation["arguments"],
        )
        .await;
        let changed = snapshot(&db).await? != before;
        if !unavailable(&result) || changed {
            escaped.push((name, result.is_ok(), changed));
        }
        drop(pool);
        db.close().await?;
    }
    assert!(
        escaped.is_empty(),
        "MCP writes after epoch rotation: {escaped:?}"
    );
    Ok(())
}

#[tokio::test]
async fn mcp_requires_matching_armed_pool_for_writes_only() -> Result<()> {
    let db = TestDb::open()
        .await?
        .context("requires isolated test hub")?;
    let case = http::Case::load("catalog_cron_mcp_toggle_job".to_owned())?;
    case.seed(&db).await?;
    let before = snapshot(&db).await?;
    let other = Pool::build(
        db.url(),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-cron-foreign".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?;
    let args = &case.fixture["invocation"]["arguments"];
    let caller = Caller::BreakGlass;
    let read = mcp::call(
        &other,
        case.project,
        &caller,
        "list_cron_jobs",
        &serde_json::json!({}),
    )
    .await?;
    assert_eq!(read["success"], true);
    assert!(unavailable(
        &mcp::call(&other, case.project, &caller, "toggle_cron_job", args).await
    ));
    let other = other.with_fence(WriteFence::new("cron-job-fence", 1));
    let capture = other.capture_fence();
    let foreign = capture
        .clone()
        .scope(mcp::call(
            &db.pool,
            case.project,
            &caller,
            "toggle_cron_job",
            args,
        ))
        .await;
    assert!(unavailable(&foreign));
    assert!(capture.refused());
    assert_eq!(snapshot(&db).await?, before);
    drop(other);
    db.close().await
}

#[tokio::test]
async fn admitted_http_write_keeps_its_epoch_across_rebind_and_revocation() -> Result<()> {
    let db = TestDb::open()
        .await?
        .context("requires isolated test hub")?;
    let case = http::Case::http("toggle_disable")?;
    case.seed(&db).await?;
    let pool = Arc::clone(&db.pool);
    let family = CronFamily::with_pool(pool.clone());
    let initial = snapshot(&db).await?;
    let old = pool.capture_fence();
    rotate(&db).await?;
    pool.rebind_fence(WriteFence::new("cron-job-fence", 2));
    let stale = old.scope(http::send(&family, case.request()?)).await?;
    let after_stale = snapshot(&db).await?;
    let current = http::send(&family, case.request()?).await?;
    let after_current = snapshot(&db).await?;
    let invalid = http::Case::http("update_no_fields")?;
    let no_op = http::send(&family, invalid.request()?).await?;
    assert!(!no_op.status.is_success());
    assert_eq!(snapshot(&db).await?, after_current);
    let before_revoke = pool.capture_fence();
    pool.revoke_fence();
    let revoked = http::send(&family, case.request()?).await?;
    let revoked_admitted = before_revoke
        .clone()
        .scope(http::send(&family, case.request()?))
        .await?;
    let after_revoked = snapshot(&db).await?;
    drop(family);
    drop(pool);
    db.close().await?;
    assert_eq!(stale.status, axum::http::StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(after_stale, initial);
    assert!(current.status.is_success());
    assert_ne!(after_current, after_stale);
    assert_eq!(revoked.status, axum::http::StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        revoked_admitted.status,
        axum::http::StatusCode::SERVICE_UNAVAILABLE
    );
    assert!(before_revoke.refused());
    assert_eq!(after_revoked, after_current);
    Ok(())
}

#[tokio::test]
async fn manual_route_refuses_epoch_change_between_request_and_admission() -> Result<()> {
    for rotate_epoch in [false, true] {
        let db = TestDb::open()
            .await?
            .context("requires isolated test hub")?;
        let case = http::Case::http("run_shell")?;
        case.seed_identity(&db).await?;
        let now = fixed_now();
        let mut scheduler = Scheduler::new(http::MACHINE, Uuid::new_v4());
        scheduler.reconcile(&db.pool, now).await?;
        case.seed_rows(&db).await?;
        let before = snapshot(&db).await?;
        let writer = Arc::clone(&db.pool);
        let scheduler = Arc::new(tokio::sync::Mutex::new(scheduler));
        let family = CronFamily::with_pool(Arc::clone(&db.pool)).with_manual(Arc::new(
            move |project, job| {
                let writer = Arc::clone(&writer);
                let scheduler = Arc::clone(&scheduler);
                Box::pin(async move {
                    if rotate_epoch {
                        let db = writer.get().await.map_err(DomainError::internal)?;
                        db.execute("UPDATE deployment_runtime SET fencing_epoch = 2", &[])
                            .await
                            .map_err(DomainError::internal)?;
                        writer.rebind_fence(WriteFence::new("cron-job-fence", 2));
                    }
                    scheduler
                        .lock()
                        .await
                        .manual(&writer, project, job, &SchedulerConfig::default(), now)
                        .await
                })
            },
        ));
        let request = case.request()?;
        let reply = http::send(&family, request).await?;
        let after = snapshot(&db).await?;
        drop(family);
        db.close().await?;
        if rotate_epoch {
            assert_eq!(reply.status, axum::http::StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(
                reply.json()?["detail"]["code"],
                "cron_scheduler_unavailable"
            );
            assert_eq!(after, before);
        } else {
            assert!(reply.status.is_success(), "{:?}", reply.json()?);
            assert_ne!(after["runs"], before["runs"]);
        }
    }
    Ok(())
}

#[tokio::test]
async fn scheduler_writes_refuse_rotated_epoch() -> Result<()> {
    let db = TestDb::open()
        .await?
        .context("requires isolated test hub")?;
    let pool = Arc::clone(&db.pool);
    let now = fixed_now();
    let config = SchedulerConfig::default();
    let machine = Uuid::new_v4();
    let user = Uuid::new_v4();
    let owner = Uuid::new_v4();
    let job = Uuid::new_v4();
    let due = Uuid::new_v4();
    let manual = Uuid::new_v4();
    let recovery_job = Uuid::new_v4();
    let pending = Uuid::new_v4();
    let interrupted = Uuid::new_v4();
    let completed = Uuid::new_v4();
    let dispatched = Uuid::new_v4();
    let execution = Uuid::new_v4();
    db.client
        .execute(
            "INSERT INTO users (id,email,name,password_hash)
             VALUES ($1,'cron-fence@example.invalid','Cron fixture','fixture')",
            &[&user],
        )
        .await?;
    db.client
        .execute(
            "INSERT INTO machines (id,owner_user_id) VALUES ($1,$2)",
            &[&machine, &user],
        )
        .await?;
    let mut scheduler = Scheduler::new(machine, owner);
    scheduler.reconcile(&pool, now).await?;
    for (id, name) in [
        (job, "pipeline"),
        (due, "due"),
        (manual, "manual"),
        (recovery_job, "recovery"),
    ] {
        seed_job(&db.client, id, db.project, name, false, now).await?;
    }
    db.client
        .execute(
            "UPDATE cron_jobs SET action_type = 'pipeline', next_run_at = NULL WHERE id = $1",
            &[&job],
        )
        .await?;
    db.client
        .execute(
            "UPDATE cron_jobs SET next_run_at = NULL WHERE id IN ($1, $2)",
            &[&manual, &recovery_job],
        )
        .await?;
    db.client
        .execute(
            "INSERT INTO pipeline_executions (id, project_id, pipeline_name, status)
             VALUES ($1, $2, 'synthetic-flow', 'waiting_approval')",
            &[&execution, &db.project],
        )
        .await?;
    db.client
        .execute(
            "INSERT INTO cron_runs
               (id, cron_job_id, machine_id, scheduler_owner, status, triggered_at, created_at,
                pipeline_execution_id)
             VALUES ($1, $5, $6, $7, 'pending', $8, $8, NULL),
                    ($2, $10, $6, $7, 'pending', $8, $8, NULL),
                    ($3, $5, $6, $7, 'completed', $8, $8 - interval '60 days', NULL),
                    ($4, $5, $6, $7, 'dispatched', $8, $8, $9)",
            &[
                &pending,
                &interrupted,
                &completed,
                &dispatched,
                &job,
                &machine,
                &owner.to_string(),
                &now,
                &execution,
                &recovery_job,
            ],
        )
        .await?;
    let claim = Runs::get(&db.client, db.project, dispatched)
        .await?
        .context("dispatched pipeline")?;
    let before = snapshot(&db).await?;
    let admitted = pool.capture_fence();
    pool.revoke_fence();
    assert!(refused(
        &admitted
            .clone()
            .scope(scheduler.tick(&pool, &config, now))
            .await
    ));
    assert!(admitted.refused());
    let unarmed = Pool::build(
        db.url(),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-cron-unarmed".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?;
    let mut unarmed_scheduler = Scheduler::new(machine, Uuid::new_v4());
    assert!(refused(&unarmed_scheduler.reconcile(&unarmed, now).await));
    assert_eq!(snapshot(&db).await?, before);
    drop(unarmed);
    pool.rebind_fence(WriteFence::new("cron-job-fence", 1));
    rotate(&db).await?;
    let before = snapshot(&db).await?;
    let mut escaped = Vec::new();
    let finish = scheduler
        .finish(&pool, pending, RunOutcome::Completed, now)
        .await;
    let changed = snapshot(&db).await? != before;
    if !refused(&finish) || changed {
        escaped.push(("finish", finish.is_ok(), changed));
    }
    let before = snapshot(&db).await?;
    let failure = Runs::fail_dispatched_pipeline(
        &pool,
        db.project,
        dispatched,
        &claim,
        execution,
        "late failure",
        now,
    )
    .await;
    let changed = snapshot(&db).await? != before;
    if !refused(&failure) || changed {
        escaped.push(("fail_dispatched_pipeline", failure.is_ok(), changed));
    }
    let before = snapshot(&db).await?;
    let result = scheduler.cleanup(&pool, &config, 30, now).await;
    let changed = snapshot(&db).await? != before;
    if !refused(&result) || changed {
        escaped.push(("cleanup", result.is_ok(), changed));
    }
    let before = snapshot(&db).await?;
    let result = scheduler
        .manual(&pool, db.project, manual, &config, now)
        .await;
    let changed = snapshot(&db).await? != before;
    if !refused(&result) || changed {
        escaped.push(("manual", result.is_ok(), changed));
    }
    let before = snapshot(&db).await?;
    let result = scheduler.tick(&pool, &config, now).await;
    let changed = snapshot(&db).await? != before;
    if !refused(&result) || changed {
        escaped.push(("tick", result.is_ok(), changed));
    }
    let before = snapshot(&db).await?;
    let mut successor = Scheduler::new(machine, Uuid::new_v4());
    let result = successor.reconcile(&pool, now).await;
    let changed = snapshot(&db).await? != before;
    if !refused(&result) || changed {
        escaped.push(("recover", result.is_ok(), changed));
    }
    drop(pool);
    db.close().await?;
    assert!(
        escaped.is_empty(),
        "scheduler writes after epoch rotation: {escaped:?}"
    );
    Ok(())
}
