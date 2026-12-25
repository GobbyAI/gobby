use anyhow::{Context, Result, ensure};
use chrono::Utc;
use serde_json::{Value, json};
use std::time::Duration;
use uuid::Uuid;

use super::super::{ADMIT_WAIT, SCHEDULE, op_call, records, repo_root, supervise, wait_until};
use super::{HANDLER, HANDLER_FAMILY, ambiguous_lend, claim, cron_fixture, fixture_config};
use super::{Hub, hub_case, recovery_driver};
use crate::cron_runtime::{CronBinding, CronSettings};
use crate::lease::NamedLock;
use crate::lifecycle::backend::BackendSupervisor;
use crate::lifecycle::ownership::{OwnerKey, OwnerRow};
use crate::lifecycle::service_inventory::StartEntry;
use crate::lifecycle::worker_exchange::ExchangeError;
use crate::lifecycle::worker_handshake::RunnerMode;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::FamilyContext;
use gobby_core::family::lifecycle::ActivationEntry;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::recovery_step::RecoverySlot;
use gobby_core::route_family::RouteFamily;
use gobby_cron::executor::ActionResult;
use gobby_cron::family::CRON;
use gobby_cron::model::RunStatus;
use gobby_cron::scheduler::{RunOutcome, SchedulerConfig};
use gobby_memory::dream::{
    DreamPlanner, DreamPlannerRequest, DreamServiceConfig, MemoryDreamService,
};
use std::sync::Arc;

const PYTHON_HANDLER: &str = "probe-python-handler";
const NIGHTLY_HANDLER: &str = "memory.dream";
const SYNTHETIC_KEYS: &[OwnerKey] = &[
    OwnerKey::CronHandler(HANDLER),
    OwnerKey::Start(StartEntry::ExpansionCleanup),
];
const NIGHTLY_KEYS: &[OwnerKey] = &[
    OwnerKey::CronHandler(NIGHTLY_HANDLER),
    OwnerKey::Start(StartEntry::ExpansionCleanup),
];

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn synthetic_due_and_direct_owners_stay_exclusive_after_respawn() -> Result<()> {
    hub_case(async |hub| {
        let observed = due_and_direct_case(hub, HANDLER).await?;
        assert_eq!(observed.python_runs, 2, "each worker completed its due job");
        assert!(observed.nightly_output.is_none());
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nightly_dream_owner_runs_only_native_body() -> Result<()> {
    hub_case(async |hub| {
        let observed = due_and_direct_case(hub, NIGHTLY_HANDLER).await?;
        assert_eq!(
            observed.python_runs, 2,
            "both workers served the Python control"
        );
        assert_eq!(
            observed.nightly_output.as_deref(),
            Some("memory dream: 0 target(s), 0 mutation(s) total; 0 noops, 0 skipped, 0 errors")
        );
        assert_eq!(observed.nightly_runs, [(String::from("completed"), false)]);
        Ok(())
    })
    .await
}

struct OwnershipResult {
    python_runs: i64,
    nightly_output: Option<String>,
    nightly_runs: Vec<(String, bool)>,
}

struct EmptyDreamPlanner;

impl DreamPlanner for EmptyDreamPlanner {
    async fn generate(&self, _request: DreamPlannerRequest) -> Result<Value, String> {
        Err("empty isolated fixture should not ask the planner".into())
    }
}

struct Jobs {
    due: Uuid,
    manual: Uuid,
    python: Uuid,
    direct_native: Uuid,
    direct_python: Uuid,
}

impl Jobs {
    async fn seed(db: &cron_fixture::TestDb, native_handler: &str) -> Result<Self> {
        let jobs = Self {
            due: Uuid::new_v4(),
            manual: Uuid::new_v4(),
            python: Uuid::new_v4(),
            direct_native: Uuid::new_v4(),
            direct_python: Uuid::new_v4(),
        };
        for (job, handler, due_now) in [
            (jobs.due, native_handler, true),
            (jobs.manual, native_handler, false),
            (jobs.python, PYTHON_HANDLER, true),
            (jobs.direct_native, native_handler, false),
            (jobs.direct_python, PYTHON_HANDLER, false),
        ] {
            cron_fixture::seed_job(
                &db.client,
                job,
                db.project,
                &job.to_string(),
                false,
                Utc::now(),
            )
            .await?;
            let mut action_config = json!({"handler": handler});
            if handler == NIGHTLY_HANDLER {
                action_config["restart_protected"] = json!(true);
            }
            db.client
                .execute(
                    "UPDATE cron_jobs SET action_type = 'handler', action_config = $2,
                 next_run_at = CASE WHEN $3 THEN now() - interval '1 second'
                                    ELSE now() + interval '1 hour' END WHERE id = $1",
                    &[&job, &action_config, &due_now],
                )
                .await?;
        }
        Ok(jobs)
    }

    async fn snapshot(&self, db: &tokio_postgres::Client) -> Result<Value> {
        let transferred = vec![self.due, self.manual, self.direct_native];
        let direct = vec![self.direct_native, self.direct_python];
        let row = db.query_one(
            "SELECT jsonb_build_object(
                 'jobs', (SELECT jsonb_agg(to_jsonb(j) ORDER BY j.id) FROM cron_jobs j WHERE j.id = ANY($1)),
                 'direct_runs', (SELECT jsonb_agg(to_jsonb(r) ORDER BY r.id) FROM cron_runs r WHERE r.cron_job_id = ANY($2)),
                 'new_runs', (SELECT coalesce(jsonb_agg(jsonb_build_object('id', r.id, 'job', r.cron_job_id, 'machine', r.machine_id) ORDER BY r.id), '[]')
                              FROM cron_runs r WHERE r.cron_job_id = ANY($1) AND NOT (r.cron_job_id = ANY($2))))",
            &[&transferred, &direct],
        ).await?;
        Ok(row.get(0))
    }
}

async fn seed_claims(
    db: &cron_fixture::TestDb,
    jobs: &Jobs,
    machine: Uuid,
    native_handler: &str,
) -> Result<Vec<Value>> {
    let user = Uuid::new_v4();
    // The direct claims belong to a second machine. The supervisor's local
    // startup reconciliation must leave them pending for the action checks.
    let claim_machine = Uuid::new_v4();
    db.client
        .execute(
            "INSERT INTO users (id, email, name, password_hash)
         VALUES ($1, 'cron-ownership@example.invalid', 'Fixture', 'fixture')",
            &[&user],
        )
        .await?;
    db.client
        .execute(
            "INSERT INTO machines (id, owner_user_id) VALUES ($1, $3), ($2, $3)",
            &[&machine, &claim_machine, &user],
        )
        .await?;
    let owner = Uuid::new_v4();
    let mut claims = Vec::new();
    for (job, handler) in [
        (jobs.direct_native, native_handler),
        (jobs.direct_python, PYTHON_HANDLER),
    ] {
        let run = Uuid::new_v4();
        db.client.execute(
            "INSERT INTO cron_runs (id, cron_job_id, machine_id, triggered_at, status, scheduler_owner)
             VALUES ($1, $2, $3, now(), 'pending', $4)",
            &[&run, &job, &claim_machine, &owner.to_string()],
        ).await?;
        claims.push(json!({
            "claim": {"run_id": run, "project_id": db.project, "machine_id": claim_machine,
                      "owner_id": owner},
            "handler": handler,
        }));
    }
    Ok(claims)
}

async fn due_and_direct_case(hub: &Hub, native_handler: &'static str) -> Result<OwnershipResult> {
    let db = cron_fixture::TestDb::open()
        .await?
        .context("the Cron rows require an isolated test database")?;
    let machine = Uuid::new_v4();
    let jobs = Jobs::seed(&db, native_handler).await?;
    let direct_claims = seed_claims(&db, &jobs, machine, native_handler).await?;
    let before = jobs.snapshot(&db.client).await?;
    let pool = deadpool_postgres::Pool::builder(deadpool_postgres::Manager::new(
        db.url().parse()?,
        tokio_postgres::NoTls,
    ))
    .build()?;
    let nightly = if native_handler == NIGHTLY_HANDLER {
        let pool = Pool::build(
            db.url(),
            PoolSettings {
                max_size: 3,
                application_name: "gobby-gdaemon-fixture-nightly-dream-owner".into(),
                acquire_timeout: ADMIT_WAIT,
            },
        )?;
        Some(Arc::new(MemoryDreamService::new(
            Arc::new(pool),
            EmptyDreamPlanner,
            DreamServiceConfig::default(),
        )))
    } else {
        None
    };
    let (dispatch, mut dispatched) = tokio::sync::mpsc::unbounded_channel();
    let (finish, mut finished) = tokio::sync::mpsc::unbounded_channel();
    let protection_pool = pool.clone();
    let mut handlers = crate::cron_runtime::NativeCronHandlers::default();
    handlers.register(native_handler, move |claim, _, _| {
        let dispatch = dispatch.clone();
        let nightly = nightly.clone();
        let pool = protection_pool.clone();
        async move {
            let result = if let Some(service) = nightly {
                let result = async {
                    let db = pool.get().await?;
                    let owner = claim
                        .run
                        .scheduler_owner
                        .as_deref()
                        .context("cron owner")?
                        .parse()?;
                    let protected = gobby_cron::protection::list(
                        &**db,
                        machine,
                        owner,
                        Utc::now(),
                        Duration::from_secs(60),
                    )
                    .await?;
                    ensure!(
                        protected
                            .iter()
                            .any(|run| run.run_id.to_string() == claim.run.id),
                        "active nightly cron row must protect restart"
                    );
                    drop(db);
                    Ok::<_, anyhow::Error>(service.run_nightly().await?)
                }
                .await
                .map_err(|error| error.to_string());
                Some(result)
            } else {
                None
            };
            let _ = dispatch.send((claim.job.id, claim.run.id, result.clone()));
            result.map_or(RunOutcome::Completed, |result| match result {
                Ok(output) => RunOutcome::Action(ActionResult {
                    status: RunStatus::Completed,
                    output: Some(output),
                    error: None,
                }),
                Err(error) => RunOutcome::Failed(error),
            })
        }
    })?;
    let binding = CronBinding::new(
        pool,
        || {
            Ok(CronSettings {
                scheduler: SchedulerConfig::default(),
                running_timeout: Duration::from_secs(60),
                check_interval_seconds: 1,
                cleanup_after_days: 7,
            })
        },
        |_, _, _| async { panic!("native handler bypassed the registry") },
        move |run| {
            let _ = finish.send(run);
            async {}
        },
    )
    .with_domain_worker(tokio::sync::watch::channel(None).1)
    .with_native_handlers(vec![native_handler], Some(Arc::new(handlers)));
    let home = hub.home.path();
    let checkout = home.join("cron-project");
    std::fs::create_dir(&checkout)?;
    let root_path = checkout
        .to_str()
        .context("fixture checkout path is UTF-8")?;
    db.client
        .execute(
            "INSERT INTO project_checkouts (machine_id, project_id, root_path) VALUES ($1, $2, $3)",
            &[&machine, &db.project, &root_path],
        )
        .await?;
    std::fs::write(home.join("machine_id"), machine.to_string())?;
    let script = json!({
        "cron_ownership_probe": {"handlers": [native_handler, PYTHON_HANDLER], "manual_job": jobs.manual,
                                 "direct_claims": direct_claims},
        "by_spawn": {
            "1": {"services.start.embedding_check": {"op_failed": "fixture failure"}},
            "2": {"periodic.schedule": {"park": true}},
        },
    });
    let mut config = fixture_config(home, &script);
    let root = repo_root();
    config.environment.insert(
        "PYTHONPATH".into(),
        std::env::join_paths([root.join("src"), root])?,
    );
    config
        .environment
        .insert("DATABASE_URL".into(), db.url().into());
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
        keys: if native_handler == NIGHTLY_HANDLER {
            NIGHTLY_KEYS
        } else {
            SYNTHETIC_KEYS
        },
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
    let mut lease = hub.lease()?;
    ensure!(
        lease.try_acquire().await?,
        "acquire the isolated supervisor lease"
    );
    let mut supervisor = BackendSupervisor::with_runner(
        Some(Arc::new(NamedLock::new(lease))),
        claim(home),
        config,
        RunnerMode::Rust,
    )
    .with_recovery(recovery_driver(Vec::new()))
    .with_native_cron(machine, RouteBackend::Native, binding)
    .with_owner_table(
        &[scheduler, handler],
        &activation,
        &FamilyContext::unconfigured(),
    )?;
    let exchange = supervisor.exchange_watch();
    let (first, parked, admitted) = supervise(&mut supervisor, async {
        ensure!(
            wait_until(ADMIT_WAIT, || op_call(home, 1, SCHEDULE).is_some()).await,
            "first worker did not reach the schedule reply: {:?}",
            records(home),
        );
        let first = jobs.snapshot(&db.client).await?;
        db.client
            .execute(
                "UPDATE cron_jobs SET next_run_at = now() WHERE id = $1",
                &[&jobs.python],
            )
            .await?;
        let client = exchange
            .borrow()
            .clone()
            .context("first worker is attached")?;
        let retired = client
            .try_request(ambiguous_lend())
            .expect("queue worker retirement");
        assert_eq!(retired.await.err(), Some(ExchangeError::Unknown));

        ensure!(
            wait_until(ADMIT_WAIT, || home.join("op-parked").exists()).await,
            "second worker did not park its schedule reply: {:?}",
            records(home),
        );
        let parked = jobs.snapshot(&db.client).await;
        std::fs::write(home.join("op-release"), "")?;
        let admitted = tokio::time::timeout(ADMIT_WAIT, dispatched.recv())
            .await
            .with_context(|| format!("native due job did not dispatch: {:?}", records(home)))?
            .context("native dispatch channel stayed open")?;
        if native_handler == NIGHTLY_HANDLER {
            let complete = tokio::time::timeout(ADMIT_WAIT, finished.recv())
                .await?
                .context("native nightly cron run did not finish")?;
            assert_eq!(complete.to_string(), admitted.1);
        }
        Ok::<_, anyhow::Error>((first, parked?, admitted))
    })
    .await?;

    assert_eq!(first, before, "generation one changed transferred rows");
    assert_eq!(
        parked, before,
        "transferred rows changed before the second schedule reply"
    );
    assert_eq!(
        admitted.0,
        jobs.due.to_string(),
        "the native scheduler claimed the due transferred job"
    );
    let after = jobs.snapshot(&db.client).await?;
    assert_eq!(
        after["direct_runs"], before["direct_runs"],
        "direct claims changed"
    );
    assert_eq!(
        after["new_runs"],
        json!([{"id": admitted.1, "job": jobs.due, "machine": machine}])
    );

    let trace = records(home);
    for spawn in 1..=2 {
        assert!(trace.iter().any(|entry| entry["spawn"] == json!(spawn)
            && entry["name"] == "services.start.embedding_check"));
    }
    assert!(
        !trace
            .iter()
            .any(|entry| entry["name"] == "services.start.expansion_cleanup")
    );
    let observations: Vec<_> = trace
        .iter()
        .filter(|entry| entry["kind"] == "cron_ownership_probe")
        .collect();
    assert_eq!(
        observations.len(),
        2,
        "one Python probe per worker: {trace:?}"
    );
    for (generation, entry) in (1..=2).zip(observations) {
        assert_eq!(entry["generation"], json!(generation));
        assert_eq!(entry["manual"], "cron_job_native_owned");
        assert_eq!(entry["direct"][0]["status"], "failed");
        assert_eq!(entry["direct"][0]["error"], "cron_job_native_owned");
        assert_eq!(entry["direct"][1]["status"], "completed");
        assert_eq!(entry["callbacks"], json!([jobs.python, jobs.direct_python]));
        let schedule = op_call(home, generation, SCHEDULE).context("worker schedule recorded")?;
        let bound = schedule["params"]["bound_natives"]
            .as_array()
            .context("bound steps array")?;
        assert!(
            bound.contains(&json!("check-due-jobs"))
                && bound.contains(&json!("run-history-cleanup"))
        );
    }
    let python_runs: i64 = db.client.query_one(
        "SELECT count(*) FROM cron_runs WHERE cron_job_id = $1 AND machine_id = $2 AND status = 'completed'",
        &[&jobs.python, &machine],
    ).await?.get(0);
    let nightly_runs = if native_handler == NIGHTLY_HANDLER {
        db.client.query(
            "SELECT status, dry_run FROM memory_dream_runs WHERE options->>'aggregate' = 'true'", &[],
        ).await?.iter().map(|row| (row.get(0), row.get(1))).collect()
    } else {
        Vec::new()
    };
    Ok(OwnershipResult {
        python_runs,
        nightly_output: admitted.2.transpose().map_err(anyhow::Error::msg)?,
        nightly_runs,
    })
}
