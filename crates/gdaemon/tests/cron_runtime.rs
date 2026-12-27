use anyhow::{Context, Result};
use gobby_core::bootstrap::RouteBackend;
use gobby_core::recovery_step::RecoverySlot;
use gobby_cron::admission::ManualAdmission;
use gobby_cron::model::RunStatus;
use gobby_cron::runs::Runs;
use gobby_cron::scheduler::{RECONCILIATION_PENDING, RunOutcome, SchedulerConfig};
use gobby_daemon::cron_runtime::CronRuntime;
use gobby_daemon::lifecycle::worker_handshake::RunnerMode;
use gobby_daemon::periodic::{AdmissionDeps, SegmentSpec};
use uuid::Uuid;

use crate::cron_fixture::{TestDb, fixed_now, seed_job};

fn prepare(
    runner: RunnerMode,
    hub: bool,
    lease: bool,
    backend: RouteBackend,
) -> Option<CronRuntime> {
    CronRuntime::prepare(
        runner,
        AdmissionDeps { hub },
        lease,
        backend,
        Uuid::new_v4(),
        Uuid::new_v4(),
    )
}

#[test]
fn roles_and_lease_gate_cron_ownership() {
    assert!(prepare(RunnerMode::Python, true, true, RouteBackend::Native).is_none());
    assert!(prepare(RunnerMode::Rust, false, true, RouteBackend::Native).is_none());
    assert!(prepare(RunnerMode::Rust, true, false, RouteBackend::Native).is_none());
    assert!(prepare(RunnerMode::Rust, true, true, RouteBackend::Proxy).is_none());
    assert!(prepare(RunnerMode::Rust, true, true, RouteBackend::Compare).is_none());
    assert!(prepare(RunnerMode::Rust, true, true, RouteBackend::Native).is_some());
}

#[test]
fn activation_switch_has_one_scheduler_owner() {
    let native = prepare(RunnerMode::Rust, true, true, RouteBackend::Native).expect("native owner");
    let old = CronRuntime::groups(None);
    let new = CronRuntime::groups(Some(&native));
    assert_eq!(old.len(), new.len());
    for (old, new) in old.iter().zip(&new) {
        assert_eq!(old.group, new.group);
        assert_eq!(old.slots, new.slots);
        if ["cron-tick", "cron-cleanup"].contains(&old.group.as_str()) {
            assert_eq!(new.slots, [RecoverySlot::CronScheduler]);
            assert_eq!(old.cadence.first_run, new.cadence.first_run);
            assert_eq!(old.cadence.next, new.cadence.next);
            assert!(matches!(
                old.segments.as_slice(),
                [SegmentSpec::Python { .. }]
            ));
            assert!(matches!(
                new.segments.as_slice(),
                [SegmentSpec::Native { .. }]
            ));
        } else {
            assert_eq!(old, new);
        }
    }
}

async fn prepare_case(fixture: &TestDb) -> Result<(CronRuntime, Uuid, Uuid)> {
    let machine = Uuid::new_v4();
    let owner = Uuid::new_v4();
    let user = Uuid::new_v4();
    fixture
        .client
        .execute(
            "INSERT INTO users (id, email, name, password_hash)
         VALUES ($1, 'runtime@example.invalid', 'Cron runtime', 'fixture')",
            &[&user],
        )
        .await?;
    fixture
        .client
        .execute(
            "INSERT INTO machines (id, owner_user_id) VALUES ($1, $2)",
            &[&machine, &user],
        )
        .await?;
    let runtime = CronRuntime::prepare(
        RunnerMode::Rust,
        AdmissionDeps { hub: true },
        true,
        RouteBackend::Native,
        machine,
        owner,
    )
    .context("runtime owner")?;
    Ok((runtime, machine, owner))
}

#[tokio::test]
async fn recovery_precedes_both_admission_paths() -> Result<()> {
    let Some(fixture) = TestDb::open().await? else {
        return Ok(());
    };
    let (mut runtime, _, _) = prepare_case(&fixture).await?;
    let id = Uuid::new_v4();
    let now = fixed_now();
    seed_job(
        &fixture.client,
        id,
        fixture.project,
        "native-gate",
        false,
        now,
    )
    .await?;
    let db = fixture.connect().await?;
    let config = SchedulerConfig::default();
    assert_eq!(
        runtime
            .manual(&fixture.pool, fixture.project, id, &config, now)
            .await
            .unwrap_err()
            .message(),
        RECONCILIATION_PENDING
    );
    assert_eq!(
        runtime
            .tick(&fixture.pool, &config, now)
            .await
            .unwrap_err()
            .message(),
        RECONCILIATION_PENDING
    );
    runtime.recover(&fixture.pool, now).await?;
    let ManualAdmission::Admitted(manual) = runtime
        .manual(&fixture.pool, fixture.project, id, &config, now)
        .await?
    else {
        panic!("reconciled runtime must admit the manual run");
    };
    let scheduled = runtime.tick(&fixture.pool, &config, now).await?;
    assert_eq!(scheduled.len(), 1);
    assert_eq!(scheduled[0].run.cron_job_id, id.to_string());
    assert_ne!(scheduled[0].run.id, manual.run.id);
    let swept = Runs::get(&db, fixture.project, Uuid::parse_str(&manual.run.id)?)
        .await?
        .context("manual run must survive the orphan sweep")?;
    assert_eq!(swept.status, RunStatus::Failed);
    Ok(())
}

#[tokio::test]
async fn cron_events_follow_committed_state() -> Result<()> {
    let Some(fixture) = TestDb::open().await? else {
        return Ok(());
    };
    let (mut runtime, machine, owner) = prepare_case(&fixture).await?;
    let db = fixture.connect().await?;
    let db_for_event = fixture.connect().await?;
    let now = fixed_now();
    let id = Uuid::new_v4();
    let project = fixture.project;
    seed_job(
        &fixture.client,
        id,
        project,
        "committed-before-event",
        false,
        now,
    )
    .await?;
    runtime.recover(&fixture.pool, now).await?;
    let run_id = Uuid::new_v4();
    db.execute(
        "INSERT INTO cron_runs (id, cron_job_id, machine_id, status, scheduler_owner, triggered_at)
         VALUES ($1, $2, $3, 'running', $4, $5)",
        &[&run_id, &id, &machine, &owner.to_string(), &now],
    )
    .await?;
    let (emit, event) = tokio::sync::oneshot::channel();
    assert!(
        runtime
            .finish(
                &fixture.pool,
                run_id,
                RunOutcome::Completed,
                now,
                |run_id| async move {
                    let visible = Runs::get(&db_for_event, project, run_id)
                        .await
                        .expect("event read")
                        .expect("committed run");
                    emit.send(visible.status).expect("event observer");
                }
            )
            .await?
    );
    assert_eq!(event.await?, RunStatus::Completed);
    assert!(
        !runtime
            .finish(
                &fixture.pool,
                run_id,
                RunOutcome::Completed,
                now,
                |_| async {
                    panic!("duplicate finish published an event");
                }
            )
            .await?
    );
    Ok(())
}
