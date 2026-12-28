//! Native cron dispatch replays the Python lifecycle recordings against real cron
//! and pipeline stores. Only the executor's environment-facing ports are faked.

#[path = "../../../../../gpipelines/tests/executor_support/mod.rs"]
mod executor_support;

use std::future::pending;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use gobby_core::family::LeaseState;
use gobby_core::write_fence::WriteFence;
use gobby_cron::runs::Runs;
use gobby_pipelines::executions::{ExecutionStatus, ExecutionStore};
use gobby_pipelines::executor::{
    ApprovalManager, BoxFuture, CommandRunner, ExecOutcome, ExecRequest, Executor,
    PipelineSessions, RegisterSession, SessionRecord,
};
use gobby_pipelines::runs::{ChildRun, RunControl, RunHost, RunPorts};
use serde_json::{Value, json};
use tokio::sync::{Notify, mpsc, watch};
use tokio::time::{interval, timeout};
use uuid::Uuid;

use super::{
    CronLease, CronSettings, MAX_DOMAIN_OP_REQUEST_BYTES, cron_fixture, machine, read_frame,
    recovered_lease, worker_binding, worker_link,
};
use executor_support::{CHILD, Delivery, Loader, Log, SYSTEM, pipeline, renderer};

const NAME: &str = "catalog-cron-pipeline";
const BOUND: Duration = Duration::from_secs(10);

struct Sessions {
    cron: Uuid,
    registrations: AtomicUsize,
}

impl PipelineSessions for Sessions {
    fn find_by_external_id<'a>(
        &'a self,
        _: &'a str,
        _: Uuid,
        _: &'a str,
    ) -> BoxFuture<'a, Result<Option<SessionRecord>, String>> {
        Box::pin(async { Ok(None) })
    }

    fn find_active_by_external_id<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
    ) -> BoxFuture<'a, Result<Option<SessionRecord>, String>> {
        Box::pin(async { Ok(None) })
    }

    fn register(&self, request: RegisterSession) -> BoxFuture<'_, Result<SessionRecord, String>> {
        Box::pin(async move {
            let id = match request.source.as_str() {
                "cron" if request.parent_session_id == SYSTEM => self.cron,
                "pipeline" if request.parent_session_id == self.cron => CHILD,
                _ => return Err(format!("unexpected session registration: {request:?}")),
            };
            self.registrations.fetch_add(1, Ordering::SeqCst);
            Ok(SessionRecord {
                id,
                parent_session_id: Some(request.parent_session_id),
            })
        })
    }

    fn register_cron(
        &self,
        request: RegisterSession,
    ) -> BoxFuture<'_, Result<SessionRecord, String>> {
        self.register(request)
    }

    fn mark_pipeline_agent_type(&self, _: Uuid) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }

    fn close(&self, _: Uuid) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }
}

struct Host;

impl RunHost for Host {
    fn lineage(&self, session: Uuid) -> BoxFuture<'_, Result<Vec<Uuid>, String>> {
        Box::pin(async move { Ok(vec![session]) })
    }

    fn session_machine(&self, _: Uuid) -> BoxFuture<'_, Result<Option<Uuid>, String>> {
        Box::pin(async { Ok(None) })
    }

    fn child_runs(&self, _: Uuid) -> BoxFuture<'_, Result<Vec<ChildRun>, String>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn kill(&self, _: Uuid) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }
}

struct Command {
    behavior: Behavior,
    entered: Notify,
    proceed: Notify,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Behavior {
    Complete,
    Fail,
    Cancel,
    Restart,
    Superseded,
    Revoked,
    LostAndRegained,
    Approval,
    Missing,
    Disabled,
}

impl Behavior {
    fn loses_lease(self) -> bool {
        matches!(
            self,
            Self::Superseded | Self::Revoked | Self::LostAndRegained
        )
    }
}

impl CommandRunner for Command {
    fn run(&self, _: ExecRequest) -> BoxFuture<'_, ExecOutcome> {
        self.entered.notify_one();
        if matches!(self.behavior, Behavior::Cancel | Behavior::Restart) {
            return Box::pin(pending());
        }
        let code = if self.behavior == Behavior::Fail {
            1
        } else {
            0
        };
        Box::pin(async move {
            self.proceed.notified().await;
            ExecOutcome::Exited {
                code,
                stdout: Vec::new(),
                stderr: Vec::new(),
            }
        })
    }
}

fn recorded(id: &str) -> Result<Value> {
    let corpus: Value = serde_json::from_str(include_str!(
        "../../../../../../tests/contracts/catalog/catalog_cron/lifecycle.json"
    ))?;
    corpus["cases"]
        .as_array()
        .context("cron lifecycle cases")?
        .iter()
        .find(|case| case["id"] == id)
        .cloned()
        .with_context(|| format!("missing Python cron recording {id}"))
}

async fn tick_at_catalog_time(
    lease: &Arc<CronLease>,
    settings: &Arc<CronSettings>,
) -> Result<usize> {
    let mut runtime = lease.runtime.lock().await;
    lease.require_worker_proof()?;
    let claims = runtime
        .tick(
            &lease.binding.pool,
            &settings.scheduler,
            cron_fixture::fixed_now(),
        )
        .await?;
    let count = claims.len();
    for claim in claims {
        ensure!(
            lease.track(&mut runtime, claim, Arc::clone(settings))?,
            "could not track the claimed catalog occurrence"
        );
    }
    Ok(count)
}

async fn exercise(id: &str, behavior: Behavior, child_status: Option<&str>) -> Result<()> {
    let oracle = recorded(id)?;
    let expected = &oracle["expect"]["result"]["outcome"]["run"];
    let expected_status = expected["status"]
        .as_str()
        .context("recorded cron status")?;
    let fixture = cron_fixture::TestDb::open()
        .await?
        .context("isolated cron test hub")?;
    let db = &fixture.client;
    let project = fixture.project;
    let machine_id = machine(&fixture).await?;
    let cron_session = Uuid::new_v4();
    for (id, source, parent) in [
        (SYSTEM, "system", None),
        (cron_session, "cron", Some(SYSTEM)),
        (CHILD, "pipeline", Some(cron_session)),
    ] {
        db.execute(
            "INSERT INTO sessions (id, external_id, project_id, machine_id, source, parent_session_id)
             VALUES ($1, $2, $3, $4, $5, $6)",
            &[&id, &id.to_string(), &project, &machine_id, &source, &parent],
        )
        .await?;
    }
    let job = Uuid::new_v4();
    cron_fixture::seed_job(
        db,
        job,
        project,
        "native-cron-oracle",
        false,
        cron_fixture::fixed_now(),
    )
    .await?;
    db.execute(
        "UPDATE cron_jobs SET action_type = 'pipeline', action_config = $2 WHERE id = $1",
        &[&job, &oracle["kwargs"]["config"]],
    )
    .await?;

    let mut step = json!({"id": "action", "exec": "fixture run"});
    if behavior == Behavior::Approval {
        step["approval"] = json!({"required": true});
    }
    let definitions = if behavior == Behavior::Missing {
        Vec::new()
    } else {
        vec![pipeline(
            json!({"name": NAME, "enabled": behavior != Behavior::Disabled, "steps": [step]}),
        )]
    };
    let loader = Loader::with(&definitions);
    let sessions = Arc::new(Sessions {
        cron: cron_session,
        registrations: AtomicUsize::new(0),
    });
    let delivery = Arc::new(Delivery {
        log: Arc::new(Log::default()),
    });
    let command = Arc::new(Command {
        behavior,
        entered: Notify::new(),
        proceed: Notify::new(),
    });
    let store = || ExecutionStore::new(Arc::clone(&fixture.pool), Some(project));
    let build_control = || {
        let executor = Executor::new(
            store(),
            renderer(),
            Arc::new(ApprovalManager::new(store())),
            command.clone(),
            SYSTEM,
        )
        .with_sessions(sessions.clone())
        .with_delivery(delivery.clone());
        Arc::new(RunControl::new(
            Arc::clone(&fixture.pool),
            RunPorts {
                machine_id,
                executor,
                loader: loader.clone(),
                sessions: sessions.clone(),
                delivery: delivery.clone(),
                host: Arc::new(Host),
            },
        ))
    };
    let control = build_control();
    let (retire, _retiring) = mpsc::unbounded_channel();
    let (driver, exchange, mut peer) = worker_link(1, retire)?;
    let (_publish, worker) = watch::channel(Some(exchange));
    let (authority, state) = watch::channel(LeaseState::Active);
    let binding = worker_binding(&fixture, worker.clone())
        .with_authority(state)
        .with_native_pipeline_control(Arc::clone(&control));
    let (lease, settings) = recovered_lease(machine_id, binding).await?;
    assert_eq!(tick_at_catalog_time(&lease, &settings).await?, 1);

    let outcome = tokio::select! {
        biased;
        result = read_frame(&mut peer, MAX_DOMAIN_OP_REQUEST_BYTES) => {
            let frame = result.map_err(|error| anyhow::anyhow!("read cron worker frame: {error:?}"))?;
            let call: Value = serde_json::from_slice(&frame)?;
            anyhow::bail!("native cron dispatch reached the Python worker: {}", call["body"]["op"]);
        }
        outcome = timeout(BOUND, async {
            if behavior != Behavior::Approval && child_status.is_some() {
                command.entered.notified().await;
                let row = db.query_one(
                    "SELECT r.pipeline_execution_id, r.status, p.status, p.launch_scope
                     FROM cron_runs r JOIN pipeline_executions p ON p.id = r.pipeline_execution_id
                     WHERE r.cron_job_id = $1 AND p.project_id = $2",
                    &[&job, &project],
                ).await?;
                assert_eq!(row.get::<_, &str>(1), "dispatched", "first step started before the cron link was committed");
                assert_eq!(row.get::<_, &str>(2), "running");
                assert_eq!(
                    row.get::<_, Value>(3),
                    json!({"kind": "no_request", "project_id": project,
                           "machine_id": machine_id, "session_id": cron_session}),
                );
                let execution: Uuid = row.get(0);
                if behavior == Behavior::Cancel {
                    control.cancel(execution, None).await?;
                }
                if behavior.loses_lease() {
                    if behavior == Behavior::Superseded {
                        db.execute(
                            "UPDATE deployment_runtime SET fencing_epoch = fencing_epoch + 1",
                            &[],
                        ).await?;
                    } else {
                        fixture.pool.revoke_fence();
                        authority.send_replace(LeaseState::Lost);
                        if behavior == Behavior::LostAndRegained {
                            // Rebinding the same persisted epoch creates a new local lease.
                            fixture.pool.rebind_fence(WriteFence::new("cron-job-fence", 1));
                            authority.send_replace(LeaseState::Active);
                        }
                    }
                    command.proceed.notify_one();
                    let mut poll = interval(Duration::from_millis(20));
                    while control.is_active(execution) {
                        poll.tick().await;
                    }
                } else {
                    command.proceed.notify_one();
                }
            }
            let mut poll = interval(Duration::from_millis(20));
            loop {
                poll.tick().await;
                let row = db.query_opt("SELECT id FROM cron_runs WHERE cron_job_id = $1", &[&job]).await?;
                let Some(row) = row else { continue };
                let run = Runs::get(db, project, row.get(0)).await?.context("claimed cron run")?;
                if serde_json::to_value(run.status)? == expected["status"]
                    && run.child.as_ref().and_then(|child| child.status.as_deref()) == child_status
                {
                    break Ok::<_, anyhow::Error>(run);
                }
            }
        }) => outcome.with_context(|| format!("cron stayed short of {expected_status}/{child_status:?}"))??,
    };
    let execution_id = outcome.pipeline_execution_id.as_deref();
    let normalize = |value: Option<&str>| {
        value.map(|text| match execution_id {
            Some(execution_id) => text.replace(execution_id, "pipeline-execution:created"),
            None => text.to_owned(),
        })
    };
    assert_eq!(
        normalize(outcome.output.as_deref()).as_deref(),
        expected["output"].as_str()
    );
    let count: i64 = db
        .query_one(
            "SELECT count(*) FROM pipeline_executions WHERE project_id = $1",
            &[&project],
        )
        .await?
        .get(0);
    assert_eq!(count, i64::from(child_status.is_some()));
    assert_eq!(
        sessions.registrations.load(Ordering::SeqCst),
        if child_status.is_some() { 2 } else { 0 }
    );
    assert_eq!(loader.requested(), [(NAME.to_owned(), project)]);
    if behavior == Behavior::Restart {
        lease.stop(BOUND).await;
        control.stop().await;
        // A successor sees the durable link even when the previous dispatcher
        // ended before learning the child outcome. This tick is not due again.
        let recovered_control = build_control();
        let binding =
            worker_binding(&fixture, worker).with_native_pipeline_control(recovered_control);
        let (successor, settings) = recovered_lease(machine_id, binding).await?;
        assert_eq!(tick_at_catalog_time(&successor, &settings).await?, 0);
        successor.stop(BOUND).await;
        let linked = Runs::get(db, project, Uuid::parse_str(&outcome.id)?)
            .await?
            .context("recovered cron run")?;
        assert_eq!(linked.pipeline_execution_id, outcome.pipeline_execution_id);
        let runs: i64 = db
            .query_one(
                "SELECT count(*) FROM cron_runs WHERE cron_job_id = $1",
                &[&job],
            )
            .await?
            .get(0);
        assert_eq!(runs, 1);
        let children: i64 = db
            .query_one(
                "SELECT count(*) FROM pipeline_executions WHERE project_id = $1",
                &[&project],
            )
            .await?
            .get(0);
        assert_eq!(children, 1);
    } else if behavior == Behavior::Fail {
        let id = Uuid::parse_str(execution_id.context("failed execution link")?)?;
        let execution = store()
            .get_execution(id)
            .await?
            .context("failed execution")?;
        assert_eq!(execution.status, ExecutionStatus::Failed);
        ensure!(
            execution.failure_error.is_some(),
            "failed execution lost its error"
        );
        assert_eq!(outcome.error, execution.failure_error);
    } else {
        assert_eq!(
            normalize(outcome.error.as_deref()).as_deref(),
            expected["error"].as_str()
        );
    }
    lease.stop(BOUND).await;
    control.stop().await;
    driver.drain().await;
    Ok(())
}

#[tokio::test]
async fn native_cron_pipeline_completes() -> Result<()> {
    exercise(
        "lifecycle_pipeline_background_success",
        Behavior::Complete,
        Some("completed"),
    )
    .await
}

#[tokio::test]
async fn native_cron_pipeline_fails() -> Result<()> {
    exercise(
        "lifecycle_pipeline_background_failure",
        Behavior::Fail,
        Some("failed"),
    )
    .await
}

#[tokio::test]
async fn native_cron_pipeline_is_cancelled() -> Result<()> {
    exercise(
        "lifecycle_pipeline_background_cancelled",
        Behavior::Cancel,
        Some("cancelled"),
    )
    .await
}

#[tokio::test]
async fn native_cron_pipeline_waits_for_approval() -> Result<()> {
    exercise(
        "lifecycle_pipeline_approval_required",
        Behavior::Approval,
        Some("waiting_approval"),
    )
    .await
}

#[tokio::test]
async fn native_cron_disabled_pipeline_has_no_execution() -> Result<()> {
    exercise("lifecycle_pipeline_disabled", Behavior::Disabled, None).await
}

#[tokio::test]
async fn native_cron_missing_pipeline_has_no_execution() -> Result<()> {
    exercise("lifecycle_pipeline_missing", Behavior::Missing, None).await
}

#[tokio::test]
async fn native_cron_restart_preserves_one_dispatch_for_the_due_tick() -> Result<()> {
    exercise(
        "lifecycle_pipeline_approval_required",
        Behavior::Restart,
        Some("running"),
    )
    .await
}

#[tokio::test]
async fn native_cron_pipeline_cannot_write_after_supersession() -> Result<()> {
    exercise(
        "lifecycle_pipeline_approval_required",
        Behavior::Superseded,
        Some("running"),
    )
    .await
}

#[tokio::test]
async fn native_cron_pipeline_cannot_write_after_revocation() -> Result<()> {
    exercise(
        "lifecycle_pipeline_approval_required",
        Behavior::Revoked,
        Some("running"),
    )
    .await
}

#[tokio::test]
async fn native_cron_pipeline_cannot_write_under_a_regained_lease() -> Result<()> {
    exercise(
        "lifecycle_pipeline_approval_required",
        Behavior::LostAndRegained,
        Some("running"),
    )
    .await
}
