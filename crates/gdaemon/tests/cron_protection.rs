use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use anyhow::{Context, Result};
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header::AUTHORIZATION};
use chrono::{DateTime, TimeDelta, Utc};
use gobby_core::bootstrap::RouteBackend;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::RouteFamily;
use gobby_cron::family::CronFamily;
use gobby_cron::protection::{self, ProtectedService};
use gobby_cron::runs::Runs;
use gobby_cron::scheduler::{Scheduler, SchedulerConfig};
use gobby_daemon::admin_lifecycle::blockers::PgBlockerCounts;
use gobby_daemon::admin_lifecycle::ports::{BlockerCounts, Blockers, PortUnavailable};
use gobby_daemon::admin_lifecycle::{RESTART_PATH, SHUTDOWN_PATH};
use gobby_daemon::cron_runtime::CronRuntime;
use gobby_daemon::front_door::proxy::client_for;
use gobby_daemon::front_door::routes::{FAMILIES, RouteTable};
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
use gobby_daemon::lifecycle::cron_guard::CronGuard;
use gobby_daemon::lifecycle::stop::control::{StopControl, StopIntent, StopRequests};
use gobby_daemon::lifecycle::worker_handshake::RunnerMode;
use gobby_daemon::periodic::{AdmissionDeps, SegmentSpec};
use gobby_daemon::startup::StartForm;
use serde_json::{Value, json};
use uuid::Uuid;

#[cfg(unix)]
use crate::admin_lifecycle::support::{Script, context, key, native_door, peer, ports, state};
use crate::cron_fixture::{TestDb, fixed_now};

const MACHINE: Uuid = Uuid::from_u128(0xc101);
const OTHER_MACHINE: Uuid = Uuid::from_u128(0xc102);
const OWNER: Uuid = Uuid::from_u128(0xc103);
const OTHER_OWNER: Uuid = Uuid::from_u128(0xc104);
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(1_440);
const PROTECTED_RUNS: &str = "/api/admin/cron/protected-runs";

async fn seed_machines(db: &TestDb) -> Result<()> {
    db.client
        .execute(
            "INSERT INTO users (id, email, name, password_hash)
             VALUES ($1, 'cron@example.test', 'Fixture', 'fixture')",
            &[&OWNER],
        )
        .await?;
    for machine in [MACHINE, OTHER_MACHINE] {
        db.client
            .execute(
                "INSERT INTO machines (id, hostname, os, owner_user_id)
                 VALUES ($1, $2, 'Fixture', $3)",
                &[&machine, &machine.to_string(), &OWNER],
            )
            .await?;
    }
    Ok(())
}

#[cfg(unix)]
async fn protection_service(db: &TestDb, now: DateTime<Utc>) -> Result<ProtectedService> {
    let client = Arc::new(db.connect().await?);
    Ok(ProtectedService(Arc::new(move || {
        let client = Arc::clone(&client);
        Box::pin(
            async move { protection::list(&*client, MACHINE, OWNER, now, DEFAULT_TIMEOUT).await },
        )
    })))
}

#[cfg(unix)]
fn stop_door(home: &std::path::Path, protected: ProtectedService) -> (FrontDoor, StopRequests) {
    let (stop, requests) = StopControl::new();
    let mut bindings = ports(Arc::new(Script::default()), stop);
    bindings.protected_runs = Arc::new(CronGuard(protected));
    let mut state = state(peer(), context(home, RunnerMode::Rust, Some(bindings)));
    state.client = client_for(StartForm::NoWorker);
    (native_door(state, FAMILIES), requests)
}

#[cfg(unix)]
fn admin_request(method: Method, path: &str) -> Result<Request<Body>> {
    Ok(Request::builder()
        .method(method)
        .uri(path)
        .header(AUTHORIZATION, format!("Bearer {}", key()))
        .body(Body::empty())?)
}

struct Seed<'a> {
    name: &'a str,
    config: Value,
    machine: Uuid,
    owner: Uuid,
    status: &'a str,
    triggered_at: DateTime<Utc>,
    started_at: Option<DateTime<Utc>>,
}

impl Seed<'_> {
    fn protected(name: &str, now: DateTime<Utc>) -> Seed<'_> {
        Seed {
            name,
            config: json!({"restart_protected": true}),
            machine: MACHINE,
            owner: OWNER,
            status: "running",
            triggered_at: now,
            started_at: None,
        }
    }

    async fn insert(self, db: &TestDb) -> Result<(Uuid, Uuid)> {
        let job = Uuid::new_v4();
        let run = Uuid::new_v4();
        db.client
            .execute(
                "INSERT INTO cron_jobs (id, project_id, name, schedule_type, interval_seconds,
                                        action_type, action_config)
                 VALUES ($1, $2, $3, 'interval', 90, 'shell', $4)",
                &[&job, &db.project, &self.name, &self.config],
            )
            .await?;
        db.client
            .execute(
                "INSERT INTO cron_runs (id, cron_job_id, machine_id, status, triggered_at,
                                        started_at, scheduler_owner, created_at)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $5)",
                &[
                    &run,
                    &job,
                    &self.machine,
                    &self.status,
                    &self.triggered_at,
                    &self.started_at,
                    &self.owner.to_string(),
                ],
            )
            .await?;
        Ok((job, run))
    }
}

#[tokio::test]
async fn protected_runs_query_matches_python() -> Result<()> {
    let Some(db) = TestDb::open().await? else {
        return Ok(());
    };
    seed_machines(&db).await?;
    let now = fixed_now();
    let started = now - TimeDelta::seconds(10);
    let (job, run) = Seed {
        config: json!({"restart_protected": true, "timeout_seconds": 32.5}),
        started_at: Some(started),
        ..Seed::protected("visible-running", now - TimeDelta::seconds(100))
    }
    .insert(&db)
    .await?;
    let future = now + TimeDelta::seconds(1);
    let (pending_job, pending) = Seed {
        status: "pending",
        config: json!({"restart_protected": "yes"}),
        ..Seed::protected("visible-pending", future)
    }
    .insert(&db)
    .await?;
    for seed in [
        Seed {
            config: json!({"restart_protected": true, "timeout_seconds": 10}),
            ..Seed::protected("at-timeout", started)
        },
        Seed {
            owner: OTHER_OWNER,
            ..Seed::protected("foreign-owner", now)
        },
        Seed {
            machine: OTHER_MACHINE,
            ..Seed::protected("foreign-machine", now)
        },
        Seed {
            status: "completed",
            ..Seed::protected("terminal", now)
        },
        Seed {
            config: json!({"restart_protected": []}),
            ..Seed::protected("unprotected", now)
        },
    ] {
        seed.insert(&db).await?;
    }

    let active = protection::list(&db.client, MACHINE, OWNER, now, DEFAULT_TIMEOUT).await?;
    assert_eq!(
        serde_json::to_value(active)?,
        json!([
            {"job_id": job, "run_id": run, "job_name": "visible-running",
             "started_at": started.to_rfc3339(), "elapsed_seconds": 10.0,
             "remaining_seconds": 22.5},
            {"job_id": pending_job, "run_id": pending, "job_name": "visible-pending",
             "started_at": future.to_rfc3339(), "elapsed_seconds": 0.0,
             "remaining_seconds": 1440.0}
        ])
    );
    Ok(())
}

#[tokio::test]
async fn protected_query_fails_closed_on_invalid_action_timeout() -> Result<()> {
    let Some(db) = TestDb::open().await? else {
        return Ok(());
    };
    seed_machines(&db).await?;
    let now = fixed_now();
    Seed {
        config: json!({"restart_protected": true, "timeout_seconds": true}),
        ..Seed::protected("invalid-timeout", now)
    }
    .insert(&db)
    .await?;

    assert!(
        protection::list(&db.client, MACHINE, OWNER, now, DEFAULT_TIMEOUT)
            .await
            .is_err()
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn protected_get_uses_the_native_query_and_existing_admission() -> Result<()> {
    let Some(db) = TestDb::open().await? else {
        return Ok(());
    };
    seed_machines(&db).await?;
    let now = fixed_now();
    let (job, run) = Seed::protected("protected-get", now).insert(&db).await?;
    let protected = protection_service(&db, now).await?;
    let home = tempfile::tempdir()?;
    let state = state(peer(), context(home.path(), RunnerMode::Rust, None));
    let family = Box::leak(Box::new(CronFamily::default().with_protected(protected)));
    let families: [&'static dyn RouteFamily<FrontDoorState>; 1] = [family];
    let modes = BTreeMap::from([("cron".into(), RouteBackend::Native)]);
    let door = FrontDoor::new(state.clone(), RouteTable::new(&families, &modes, &state));
    let unsigned = Request::get(PROTECTED_RUNS).body(Body::empty())?;
    let refused = door.handle(unsigned, peer(), false).await;
    let admitted = door
        .handle(admin_request(Method::GET, PROTECTED_RUNS)?, peer(), false)
        .await;
    assert_eq!(admitted.status(), StatusCode::OK);
    assert_eq!(refused.status(), StatusCode::UNAUTHORIZED);
    let body: Value = serde_json::from_slice(&to_bytes(admitted.into_body(), 4096).await?)?;
    assert_eq!(
        body,
        json!({"runs": [{
            "job_id": job, "run_id": run, "job_name": "protected-get",
            "started_at": now.to_rfc3339(), "elapsed_seconds": 0.0, "remaining_seconds": 1440.0
        }]})
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn restart_guard_honors_wait_and_force() -> Result<()> {
    let Some(db) = TestDb::open().await? else {
        return Ok(());
    };
    seed_machines(&db).await?;
    let now = fixed_now();
    let (_, run) = Seed::protected("protected-guard", now).insert(&db).await?;
    let home = tempfile::tempdir()?;
    // The CLI owns --wait and polls the same list used by the stop guard.
    for path in [RESTART_PATH, SHUTDOWN_PATH] {
        let (door, mut requests) = stop_door(home.path(), protection_service(&db, now).await?);
        let response = door
            .handle(admin_request(Method::POST, path)?, peer(), false)
            .await;
        assert_eq!(response.status(), StatusCode::CONFLICT, "{path}");
        let body: Value = serde_json::from_slice(&to_bytes(response.into_body(), 4096).await?)?;
        assert_eq!(body["protected_runs"][0]["run_id"], json!(run));
        assert!(requests.try_recv().is_none());
    }
    let (door, mut requests) = stop_door(home.path(), protection_service(&db, now).await?);
    let forced = format!("{RESTART_PATH}?force=true");
    let response = door
        .handle(admin_request(Method::POST, &forced)?, peer(), false)
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        requests.try_recv().map(|stop| stop.request.intent),
        Some(StopIntent::Restart)
    );

    let after_expiry = now + TimeDelta::seconds(1_440);
    let (door, mut requests) = stop_door(home.path(), protection_service(&db, after_expiry).await?);
    let response = door
        .handle(admin_request(Method::POST, RESTART_PATH)?, peer(), false)
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        requests.try_recv().map(|stop| stop.request.intent),
        Some(StopIntent::Restart)
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn forced_stop_requeues_protected_run_about_a_minute_after_restart() -> Result<()> {
    let Some(db) = TestDb::open().await? else {
        return Ok(());
    };
    seed_machines(&db).await?;
    let now = fixed_now();
    let last_run = now - TimeDelta::hours(1);
    let later = now + TimeDelta::minutes(10);
    let mut client = db.connect().await?;
    let mut scheduler = Scheduler::new(MACHINE, OWNER);
    scheduler.reconcile(&mut client, now).await?;
    let (job, run) = Seed::protected("retry-after-restart", now)
        .insert(&db)
        .await?;
    let (parked, parked_run) = Seed::protected("stay-parked", now).insert(&db).await?;
    let (once, once_run) = Seed::protected("stay-disabled", now).insert(&db).await?;
    client
        .execute(
            "UPDATE cron_jobs SET next_run_at = $1, last_run_at = $2, last_status = 'failed',
                              consecutive_failures = 2",
            &[&later, &last_run],
        )
        .await?;
    client
        .execute(
            "UPDATE cron_jobs SET next_run_at = NULL, is_system = TRUE WHERE id = $1",
            &[&parked],
        )
        .await?;
    client.execute(
        "UPDATE cron_jobs SET enabled = FALSE, schedule_type = 'once', run_at = $2 WHERE id = $1",
        &[&once, &now],
    ).await?;

    let (cancelled, cancellation) = tokio::sync::oneshot::channel();
    assert!(scheduler.track(run, |mut stop| async move {
        let _ = stop.wait_for(|stopping| *stopping).await;
        let _ = cancelled.send(());
    }));
    let home = tempfile::tempdir()?;
    let (door, mut requests) = stop_door(home.path(), protection_service(&db, now).await?);
    let forced = format!("{SHUTDOWN_PATH}?force=true");
    let response = door
        .handle(admin_request(Method::POST, &forced)?, peer(), false)
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        requests.try_recv().map(|stop| stop.request.intent),
        Some(StopIntent::Stop)
    );
    scheduler.stop().await;
    cancellation.await?;

    let status = |row: tokio_postgres::Row| row.get::<_, String>(0);
    assert_eq!(
        status(
            client
                .query_one("SELECT status FROM cron_runs WHERE id = $1", &[&run])
                .await?
        ),
        "running"
    );
    let mut recovered = scheduler.successor(OTHER_OWNER);
    let report = recovered.reconcile(&mut client, now).await?;
    assert_eq!((report.interrupted, report.requeued), (3, 1));
    let scheduled = now + TimeDelta::seconds(60);
    for (id, expected_next) in [(job, Some(scheduled)), (parked, None), (once, Some(later))] {
        let row = client.query_one(
            "SELECT next_run_at, last_run_at, last_status, consecutive_failures FROM cron_jobs WHERE id = $1",
            &[&id],
        ).await?;
        assert_eq!(row.get::<_, Option<DateTime<Utc>>>(0), expected_next);
        assert_eq!(row.get::<_, DateTime<Utc>>(1), last_run);
        assert_eq!(row.get::<_, String>(2), "failed");
        assert_eq!(row.get::<_, i32>(3), 2);
    }
    for run in [run, parked_run, once_run] {
        assert_eq!(
            status(
                client
                    .query_one("SELECT status FROM cron_runs WHERE id = $1", &[&run])
                    .await?
            ),
            "interrupted"
        );
    }
    let config = SchedulerConfig::default();
    assert!(
        recovered
            .tick(&mut client, &config, scheduled - TimeDelta::seconds(1))
            .await?
            .is_empty()
    );
    let claims = recovered.tick(&mut client, &config, scheduled).await?;
    assert_eq!(claims.len(), 1);
    assert_eq!(claims[0].job.id, job.to_string());
    Ok(())
}

#[cfg(unix)]
#[test]
fn temporary_count_route_is_absent() -> Result<()> {
    const REMOVED: &str = "/api/admin/cron/active-run-count";
    let home = tempfile::tempdir()?;
    let state = state(peer(), context(home.path(), RunnerMode::Rust, None));
    let modes = BTreeMap::from([("cron".into(), RouteBackend::Native)]);
    let routes = RouteTable::new(FAMILIES, &modes, &state);
    assert_eq!(routes.claim_owner(&Method::GET, REMOVED, false), None);
    let (parts, _) = Request::get(REMOVED).body(())?.into_parts();
    let cron = CronFamily::default();
    assert!(!RouteFamily::<FrontDoorState>::claims(&cron, &parts));
    Ok(())
}

#[tokio::test]
async fn cron_never_deletes_mailbox_rows() -> Result<()> {
    let Some(db) = TestDb::open().await? else {
        return Ok(());
    };
    seed_machines(&db).await?;
    let mut client = db.connect().await?;
    let now = fixed_now();
    let session = Uuid::new_v4();
    let message = Uuid::new_v4();
    let delivered = now - TimeDelta::days(60);
    client
        .execute(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id)
         VALUES ($1, $2, $3, 'codex', $4)",
            &[&session, &session.to_string(), &MACHINE, &db.project],
        )
        .await?;
    client.execute(
        "INSERT INTO inter_session_messages (id, from_session, to_session, content, sent_at, delivered_at)
         VALUES ($1, $2, $2, 'fixture delivered message', $3, $3)",
        &[&message, &session, &delivered],
    ).await?;
    let runtime = CronRuntime::prepare(
        RunnerMode::Rust,
        AdmissionDeps { hub: true },
        true,
        RouteBackend::Native,
        MACHINE,
        OWNER,
    )
    .context("native Cron owns the isolated lease")?;
    let mailbox = |runtime| {
        CronRuntime::groups(runtime)
            .into_iter()
            .filter(|group| {
                group.segments.iter().any(|segment| match segment {
                    SegmentSpec::Python { steps, .. } => steps
                        .iter()
                        .any(|step| step == "delivered-mailbox-retention"),
                    SegmentSpec::Native { step, .. } => step == "delivered-mailbox-retention",
                })
            })
            .collect::<Vec<_>>()
    };
    let python_mailbox = mailbox(None);
    assert_eq!(python_mailbox.len(), 1);
    assert_eq!(mailbox(Some(&runtime)), python_mailbox);

    let mut scheduler = Scheduler::new(MACHINE, OWNER);
    scheduler.reconcile(&mut client, now).await?;
    let config = SchedulerConfig::default();
    scheduler.tick(&mut client, &config, now).await?;
    scheduler.cleanup(&mut client, &config, 7, now).await?;
    let row = client
        .query_one(
            "SELECT delivered_at, content FROM inter_session_messages WHERE id = $1",
            &[&message],
        )
        .await?;
    assert_eq!(row.get::<_, DateTime<Utc>>(0), delivered);
    assert_eq!(row.get::<_, String>(1), "fixture delivered message");
    Ok(())
}

#[tokio::test]
async fn handoff_combines_both_counts_and_refuses_either_failure() -> Result<()> {
    let Some(db) = TestDb::open().await? else {
        return Ok(());
    };
    seed_machines(&db).await?;
    Seed::protected("handoff-local", fixed_now())
        .insert(&db)
        .await?;
    Seed {
        machine: OTHER_MACHINE,
        ..Seed::protected("handoff-foreign", fixed_now())
    }
    .insert(&db)
    .await?;
    let session = Uuid::new_v4();
    db.client
        .execute(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id)
             VALUES ($1, $2, $3, 'codex', $4)",
            &[&session, &session.to_string(), &MACHINE, &db.project],
        )
        .await?;
    db.client
        .execute(
            "INSERT INTO agent_runs (id, machine_id, parent_session_id, provider, status, prompt)
             VALUES (gen_random_uuid(), $1, $2, 'codex', 'queued', 'fixture')",
            &[&MACHINE, &session],
        )
        .await?;

    let pool = Arc::new(Pool::build(
        db.url(),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-cron-handoff-fixture".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?);
    let calls = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&calls);
    let counts = PgBlockerCounts::new(pool).with_cron_count(Arc::new(move |client, machine| {
        observed.fetch_add(1, Ordering::Relaxed);
        Box::pin(async move {
            Runs::count_running(client, machine)
                .await
                .map_err(|_| PortUnavailable)
        })
    }));
    let machine = MACHINE.to_string();
    let both = counts.counts(&machine).await;

    db.client
        .batch_execute("ALTER TABLE cron_runs RENAME TO unavailable_cron_runs")
        .await?;
    let cron_failure = counts.counts(&machine).await;
    db.client
        .batch_execute(
            "ALTER TABLE unavailable_cron_runs RENAME TO cron_runs;
         ALTER TABLE agent_runs RENAME TO unavailable_agent_runs;",
        )
        .await?;
    let agent_failure = counts.counts(&machine).await;

    assert_eq!(
        both.ok(),
        Some(Blockers {
            agent_runs: 1,
            cron_runs: 1
        })
    );
    assert!(matches!(cron_failure, Err(PortUnavailable)));
    assert!(matches!(agent_failure, Err(PortUnavailable)));
    assert_eq!(
        calls.load(Ordering::Relaxed),
        3,
        "read cron even when the agent query failed"
    );
    Ok(())
}
