use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use chrono::Utc;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::FamilyContext;
use gobby_core::family::lifecycle::ActivationEntry;
use gobby_core::recovery_step::RecoverySlot;
use gobby_core::route_family::RouteFamily;
use gobby_cron::family::CRON;
use gobby_cron::scheduler::SchedulerConfig;
use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};
use tokio::time::timeout;
use uuid::Uuid;

use super::super::{ADMIT_WAIT, QUIET, SCHEDULE, op_call, records, started_groups, wait_until};
use super::recovery_driver;
use super::{HANDLER, HANDLER_FAMILY, Hub, claim, cron_fixture, fixture_config, hub_case};
use crate::cron_runtime::{CronBinding, CronSettings};
use crate::lease::NamedLock;
use crate::lifecycle::backend::{BackendSupervisor, SupervisorExit};
use crate::lifecycle::ownership::{OwnerKey, OwnerRow};
use crate::lifecycle::service_inventory::StartEntry;
use crate::lifecycle::worker_handshake::RunnerMode;

const CONTROL: &str = "resource-monitor";
const TICK: &str = "cron-tick";
const CLEANUP: &str = "cron-cleanup";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Proof {
    Complete,
    MissingStartupOmission,
    PythonCleanupSegment,
}

impl Proof {
    fn script(self) -> Value {
        let cleanup = if self == Self::PythonCleanupSegment {
            json!({"segment": 0, "kind": "python"})
        } else {
            json!({"segment": 0, "kind": "native", "step": "run-history-cleanup"})
        };
        let mut script = json!({"periodic.schedule": {"reply": {"groups": [
            {"group": CONTROL, "first_run_ms": 0, "segments": [{"segment": 0, "kind": "python"}]},
            {"group": TICK, "first_run_ms": 0, "segments": [{"segment": 0, "kind": "native", "step": "check-due-jobs"}]},
            {"group": CLEANUP, "first_run_ms": 0, "segments": [cleanup]},
        ]}}});
        if self == Self::MissingStartupOmission {
            script["services.start.embedding_check"] = json!({"op_failed": "fixture failure"});
        }
        script
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn supervisor_cron_cohort_requires_fresh_proof_on_same_generation_takeover() -> Result<()> {
    hub_case(async |hub| {
        let db = cron_fixture::TestDb::open()
            .await?
            .context("the Cron rows require an isolated database")?;
        let user = Uuid::new_v4();
        let machine = Uuid::new_v4();
        db.client
            .execute(
                "INSERT INTO users (id, email, name, password_hash)
             VALUES ($1, 'cron-lease-proof@example.invalid', 'Fixture', 'fixture')",
                &[&user],
            )
            .await?;
        db.client
            .execute(
                "INSERT INTO machines (id, owner_user_id) VALUES ($1, $2)",
                &[&machine, &user],
            )
            .await?;

        let (old_epoch, old_owner) =
            exercise_lease(hub, &db, machine, Proof::Complete, true).await?;
        let (no_start_epoch, _) =
            exercise_lease(hub, &db, machine, Proof::MissingStartupOmission, false).await?;
        let (partial_epoch, _) =
            exercise_lease(hub, &db, machine, Proof::PythonCleanupSegment, false).await?;
        let (fresh_epoch, fresh_owner) =
            exercise_lease(hub, &db, machine, Proof::Complete, false).await?;

        assert!(
            old_epoch < no_start_epoch
                && no_start_epoch < partial_epoch
                && partial_epoch < fresh_epoch
        );
        assert_ne!(
            old_owner.context("predecessor claimed a run")?,
            fresh_owner.context("fresh owner claimed a run")?
        );
        Ok(())
    })
    .await
}

async fn exercise_lease(
    hub: &Hub,
    db: &cron_fixture::TestDb,
    machine: Uuid,
    proof: Proof,
    lose_lease: bool,
) -> Result<(i64, Option<String>)> {
    let due = Uuid::new_v4();
    let interrupted_job = Uuid::new_v4();
    for job in [due, interrupted_job] {
        cron_fixture::seed_job(
            &db.client,
            job,
            db.project,
            &job.to_string(),
            false,
            Utc::now(),
        )
        .await?;
        db.client.execute(
            "UPDATE cron_jobs SET action_type = 'handler', action_config = $2, enabled = $3 WHERE id = $1",
            &[&job, &json!({"handler": HANDLER}), &(job == due)],
        ).await?;
    }
    let interrupted_run = Uuid::new_v4();
    db.client
        .execute(
            "INSERT INTO cron_runs (id, cron_job_id, machine_id, triggered_at, status)
         VALUES ($1, $2, $3, now(), 'pending')",
            &[&interrupted_run, &interrupted_job, &machine],
        )
        .await?;

    let pool = db.pool.clone();
    let (sent, mut dispatches) = mpsc::unbounded_channel();
    let binding = CronBinding::new(
        pool,
        || {
            Ok(CronSettings {
                scheduler: SchedulerConfig::default(),
                running_timeout: Duration::from_secs(60),
                shell_pipe_drain_grace: Duration::ZERO,
                check_interval_seconds: 1,
                cleanup_after_days: 7,
            })
        },
        move |claim, _, _, _| {
            let _ = sent.send((claim.job.id, claim.run.id));
            async { None }
        },
        |_| async {},
    );
    let home = tempfile::tempdir_in(hub.home.path())?;
    let home = home.path();
    let lease = super::acquire_cron_lease(db).await?;
    let epoch = lease.fence().context("the lease has a fence")?.epoch;
    let lease_name = lease.application_name().to_owned();
    let mut lease_state = lease.subscribe();
    let scheduler = OwnerRow {
        keys: &[
            OwnerKey::Recovery(RecoverySlot::CronScheduler),
            OwnerKey::PeriodicStep("check-due-jobs"),
            OwnerKey::PeriodicStep("run-history-cleanup"),
        ],
        family: RouteFamily::<()>::name(&CRON),
        cut: |_| true,
    };
    let handler = OwnerRow {
        keys: &[
            OwnerKey::CronHandler(HANDLER),
            OwnerKey::Start(StartEntry::ExpansionCleanup),
        ],
        family: HANDLER_FAMILY.0,
        cut: |_| true,
    };
    let activation = [
        ActivationEntry {
            family: &CRON,
            backend: RouteBackend::Native,
        },
        ActivationEntry {
            family: &HANDLER_FAMILY,
            backend: RouteBackend::Native,
        },
    ];
    let mut supervisor = BackendSupervisor::with_runner(
        Some(Arc::new(NamedLock::new(lease))),
        claim(home),
        fixture_config(home, &proof.script()),
        RunnerMode::Rust,
    )
    .with_recovery(recovery_driver(Vec::new()))
    .with_native_cron(machine, RouteBackend::Native, binding)
    .with_owner_table(
        &[scheduler, handler],
        &activation,
        &FamilyContext::unconfigured(),
    )?;

    let (stop, stopped) = watch::channel(false);
    let observe =
        async {
            let result = async {
            ensure!(
                wait_until(ADMIT_WAIT, || started_groups(home, 1).contains(CONTROL)).await,
                "unrelated worker group did not start with {proof:?}: {:?}", records(home),
            );
            let dispatched = if proof == Proof::Complete {
                Some(timeout(ADMIT_WAIT, dispatches.recv()).await?
                    .context("native Cron dispatch channel stayed open")?)
            } else {
                ensure!(timeout(QUIET, dispatches.recv()).await.is_err(),
                    "incomplete proof {proof:?} must withhold Cron while the unrelated group runs");
                None
            };
            if lose_lease {
                let terminated: bool = db.client.query_one(
                    "SELECT pg_terminate_backend(pid, 5000) FROM pg_stat_activity
                     WHERE datname = current_database() AND application_name = $1",
                    &[&lease_name],
                ).await?.try_get(0)?;
                ensure!(terminated, "the fixture lease backend terminated");
                timeout(ADMIT_WAIT, lease_state.changed()).await??;
            }
            Ok::<_, anyhow::Error>(dispatched)
        }.await;
            if !lose_lease || result.is_err() {
                let _ = stop.send(true);
            }
            result
        };
    // Keep the supervisor's lifetime future off the debug test thread's stack.
    let (exit, observed) = tokio::join!(Box::pin(supervisor.run(stopped)), observe);
    let observed = observed?;
    assert_eq!(
        exit?,
        if lose_lease {
            SupervisorExit::LeaseLost
        } else {
            SupervisorExit::Stopped
        }
    );
    assert_eq!(supervisor.issued_generations(), 1);
    let schedule = op_call(home, 1, SCHEDULE).context("the worker negotiated its schedule")?;
    assert_eq!(schedule["params"]["generation"], 1);
    let bound = schedule["params"]["bound_natives"]
        .as_array()
        .context("bound steps array")?;
    assert!(
        bound.contains(&json!("check-due-jobs")) && bound.contains(&json!("run-history-cleanup"))
    );
    assert_eq!(
        started_groups(home, 1),
        std::collections::BTreeSet::from([CONTROL.to_owned()])
    );
    assert!(op_call(home, 1, "cron.startup_reconcile").is_none());

    let status: String = db
        .client
        .query_one(
            "SELECT status FROM cron_runs WHERE id = $1",
            &[&interrupted_run],
        )
        .await?
        .get(0);
    assert_eq!(
        status,
        if proof == Proof::MissingStartupOmission {
            "pending"
        } else {
            "interrupted"
        }
    );
    let rows = db.client.query(
        "SELECT id::text, scheduler_owner FROM cron_runs WHERE cron_job_id = $1 AND machine_id = $2",
        &[&due, &machine],
    ).await?;
    let owner = if let Some((job, run)) = observed {
        assert_eq!(job, due.to_string());
        assert_eq!(rows.len(), 1, "one native due claim with complete proof");
        assert_eq!(rows[0].get::<_, String>(0), run);
        Some(rows[0].get::<_, String>(1))
    } else {
        assert!(rows.is_empty(), "no durable due claim with {proof:?}");
        None
    };
    db.client
        .execute(
            "UPDATE cron_jobs SET enabled = false WHERE id = $1",
            &[&due],
        )
        .await?;
    Ok((epoch, owner))
}
