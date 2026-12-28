use super::*;
use crate::lease::{ActiveDaemonLease, LeaseMode};
use gobby_code::node::hub::{IndexLease, job_reconcile::NightlyReconcileReceipt};
use gobby_codeindex::jobs::JobOutcome;
use gobby_codeindex::jobs::maintenance::MaintenanceLaunch;
use gobby_codeindex::jobs::maintenance_launch::LaunchLease;
use gobby_codeindex::jobs::nightly::{NightlyJob, NightlyReport, NightlySettings, NightlyStore};
use gobby_codeindex::jobs::sync::{IndexedProject, ProjectionFailure, StoreError};
use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

const CHILD_START_BOUND: Duration = Duration::from_secs(30);

#[derive(Clone, Copy)]
enum Loss {
    None,
    Mark,
    Publish,
}

#[tokio::test]
async fn nightly_claim_without_lease_loss_completes() -> Result<()> {
    let result = run_case(Loss::None).await?;
    assert_eq!(
        result.outcome,
        JobOutcome::Completed(NightlyReport {
            completed: 2,
            failed: 0,
            skipped: 0,
        })
    );
    assert_eq!(
        result.commands,
        "first repair\nfirst vector\nnext repair\nnext vector\n"
    );
    assert_eq!(result.opens, 2);
    assert_eq!((result.repairs, result.receipts), (2, 2));
    Ok(())
}

#[tokio::test]
async fn nightly_claim_lost_mark_refuses_next_command_and_records() -> Result<()> {
    let result = run_case(Loss::Mark).await?;
    assert_eq!(
        result.outcome,
        JobOutcome::Completed(NightlyReport {
            completed: 0,
            failed: 1,
            skipped: 0,
        })
    );
    assert_eq!(result.commands, "first repair\n");
    assert_eq!(result.opens, 1);
    assert_eq!((result.repairs, result.receipts), (0, 0));
    Ok(())
}

#[tokio::test]
async fn nightly_claim_published_lease_loss_reaps_running_child() -> Result<()> {
    let result = run_case(Loss::Publish).await?;
    assert_eq!(result.outcome, JobOutcome::Stopped);
    assert_eq!(result.commands, "first repair\n");
    assert_eq!(result.opens, 1);
    assert_eq!((result.repairs, result.receipts), (0, 0));
    Ok(())
}

struct Observation {
    outcome: JobOutcome<NightlyReport>,
    commands: String,
    opens: usize,
    repairs: usize,
    receipts: usize,
}

async fn run_case(loss: Loss) -> Result<Observation> {
    let fixture = cron_fixture::TestDb::open()
        .await?
        .context("isolated PostgreSQL hub required")?;
    let machine = tests::machine(&fixture).await?;
    let home = tempfile::tempdir()?;
    let root = home.path();
    let binary = root.join("gcode");
    for name in ["first", "next"] {
        let metadata = root.join(name).join(".gobby");
        fs::create_dir_all(&metadata)?;
        fs::write(
            metadata.join("project.json"),
            json!({"id": name}).to_string(),
        )?;
    }
    fs::write(
        &binary,
        r#"#!/bin/sh
cd "$NIGHTLY_TEST_ROOT" || exit 1
printf '%s %s\n' "$NIGHTLY_TEST_PROJECT" "$1" >> commands
if [ "$1" = repair ]; then
    if [ "$NIGHTLY_TEST_PROJECT" = first ]; then
        printf '%s\n' "$$" > pid
        while [ ! -f release ]; do /bin/sleep 0.01; done
    fi
    printf '%s\n' '{}'
else
    printf '%s\n' '{"success":true,"inventory_digest":"first","points_scanned":2,"pg_symbols":1}'
fi
"#,
    )?;
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o700))?;

    let mut owner = ActiveDaemonLease::new(
        Arc::clone(&fixture.pool),
        &machine.to_string(),
        &Uuid::new_v4().to_string(),
        LeaseMode::Standalone,
    )?;
    anyhow::ensure!(owner.try_acquire().await?, "fixture lease must acquire");
    let fence = owner.write_fence().context("fixture write fence")?;
    fixture.pool.rebind_fence(fence.clone());
    let capture = fixture.pool.capture_fence();
    let pool = Arc::clone(&fixture.pool);
    let store_capture = capture.clone();
    let store = Arc::new(Store {
        root: root.to_owned(),
        lease: IndexLease::new(fence.clone(), move || {
            store_capture.with_current_binding(&pool, || ()).is_ok()
        }),
        opens: AtomicUsize::new(0),
        repairs: AtomicUsize::new(0),
        receipts: AtomicUsize::new(0),
    });

    let (send, mut settled) = mpsc::unbounded_channel();
    let job_runner = Arc::new(NightlyJob::new(binary, store.clone(), store.clone()));
    let receipt_dir = root.to_owned();
    let handler_started = Arc::new(AtomicBool::new(false));
    let started = Arc::clone(&handler_started);
    let mut handlers = NativeCronHandlers::default();
    handlers.register(HANDLER, move |claim, _, stop| {
        let runner = Arc::clone(&job_runner);
        let settings = NightlySettings {
            timeout: Duration::from_secs(30),
            concurrency: 1,
            apply: false,
            report_limit_bytes: 4096,
            receipt_dir: receipt_dir.clone(),
        };
        let send = send.clone();
        let started = Arc::clone(&started);
        async move {
            started.store(true, Ordering::Release);
            let result = runner.run(&claim.run.id, settings, stop).await;
            let _ = send.send(result);
            RunOutcome::Completed
        }
    })?;
    let cron = CronBinding::new(
        Arc::clone(&fixture.pool),
        || {
            Ok(CronSettings {
                scheduler: SchedulerConfig::default(),
                running_timeout: Duration::from_secs(30),
                shell_pipe_drain_grace: Duration::ZERO,
                check_interval_seconds: 1,
                cleanup_after_days: 7,
            })
        },
        |_, _, _, _| async { None },
        |_| async {},
    )
    .with_authority(owner.subscribe())
    .with_native_handlers(vec![HANDLER], Some(Arc::new(handlers)));
    let cron = CronLease::new(
        Arc::new(cron),
        CronRuntime {
            scheduler: Scheduler::new(machine, Uuid::new_v4()),
        },
        false,
        &fence,
    )?;
    cron.recover().await?;
    let job = Uuid::new_v4();
    cron_fixture::seed_job(
        &fixture.client,
        job,
        fixture.project,
        "lease loss",
        false,
        Utc::now(),
    )
    .await?;
    fixture.client.execute(
        "UPDATE cron_jobs SET action_type = 'handler', action_config = $2, is_system = true WHERE id = $1",
        &[&job, &json!({"handler": HANDLER})],
    ).await?;
    let ManualAdmission::Admitted(claim) = cron.manual(fixture.project, job).await? else {
        anyhow::bail!("fixture claim must admit");
    };
    let run_id = claim.run.id.parse::<Uuid>()?;
    let mut last_status = claim.run.status;

    let pid = tokio::time::timeout(CHILD_START_BOUND, async {
        let mut poll = tokio::time::interval(Duration::from_millis(10));
        loop {
            tokio::select! {
                outcome = settled.recv() => {
                    let run = Runs::get(&fixture.client, fixture.project, run_id).await?;
                    anyhow::bail!(
                        "nightly job settled before launching the first child: {outcome:?}; stored status: {:?}",
                        run.map(|run| run.status),
                    );
                }
                _ = poll.tick() => {
                    if let Ok(pid) = fs::read_to_string(root.join("pid"))
                        && pid.ends_with('\n')
                    {
                        return Ok(pid.trim().parse::<u32>()?);
                    }
                    let run = Runs::get(&fixture.client, fixture.project, run_id)
                        .await?
                        .context("fixture cron run disappeared")?;
                    last_status = run.status;
                    if !matches!(run.status, RunStatus::Pending | RunStatus::Running) {
                        anyhow::bail!("cron run reached {:?} before launching the first child", run.status);
                    }
                }
            }
        }
    })
    .await;
    let pid = match pid {
        Ok(pid) => pid?,
        Err(error) => {
            let handler_started = handler_started.load(Ordering::Acquire);
            cron.stop(LEASE_LOSS_BOUND).await;
            return Err(error).with_context(|| {
                format!(
                    "first repair child did not start (stored status: {last_status:?}, handler started: {handler_started})"
                )
            });
        }
    };
    assert!(child_alive(pid)?);
    assert!(capture.write_fence_for(&fixture.pool).is_ok());

    let settle_by = tokio::time::Instant::now() + LEASE_LOSS_BOUND;
    match loss {
        Loss::None => {}
        Loss::Mark => {
            fence.mark_lost();
            assert_eq!(*owner.subscribe().borrow(), LeaseState::Active);
        }
        Loss::Publish => {
            owner.loss().publish_unverified();
            assert_eq!(*owner.subscribe().borrow(), LeaseState::Lost);
        }
    }
    if !matches!(loss, Loss::None) {
        assert!(capture.write_fence_for(&fixture.pool).is_err());
        assert!(store.check_admitted().is_err());
    }
    if !matches!(loss, Loss::Publish) {
        fs::write(root.join("release"), [])?;
    }
    let result = tokio::time::timeout_at(settle_by, settled.recv()).await;
    let alive_after_result = child_alive(pid)?;
    cron.stop(LEASE_LOSS_BOUND).await;
    let outcome = result
        .context("nightly claim did not settle within the lease-loss bound")?
        .context("nightly claim did not report an outcome")?;
    assert!(
        !alive_after_result,
        "nightly child must be reaped before settlement"
    );
    let observation = Observation {
        outcome,
        commands: fs::read_to_string(root.join("commands"))?,
        opens: store.opens.load(Ordering::Relaxed),
        repairs: store.repairs.load(Ordering::Relaxed),
        receipts: store.receipts.load(Ordering::Relaxed),
    };
    owner.release().await?;
    drop(cron);
    drop(store);
    drop(owner);
    fixture.close().await?;
    Ok(observation)
}

fn child_alive(pid: u32) -> Result<bool> {
    Ok(std::process::Command::new("/bin/kill")
        .args(["-0", &pid.to_string()])
        .output()?
        .status
        .success())
}

struct Store {
    root: PathBuf,
    lease: IndexLease,
    opens: AtomicUsize,
    repairs: AtomicUsize,
    receipts: AtomicUsize,
}

impl NightlyStore for Store {
    fn list_projects(&self) -> Result<Vec<IndexedProject>, StoreError> {
        Ok(["first", "next"]
            .into_iter()
            .map(|id| IndexedProject {
                id: id.to_owned(),
                root: Some(self.root.join(id)),
            })
            .collect())
    }

    fn registry_state(&self, _: &str) -> Result<(bool, bool), StoreError> {
        Ok((true, false))
    }

    fn check_admitted(&self) -> Result<(), String> {
        self.lease.check().map_err(|error| error.to_string())
    }

    fn record_repair(
        &self,
        _: &str,
        _: &str,
        _: &Path,
        _: Duration,
        _: Result<(), &ProjectionFailure>,
    ) {
        if self.lease.check().is_ok() {
            self.repairs.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn record_receipt(&self, _: &NightlyReconcileReceipt) -> Result<(), StoreError> {
        self.check_admitted().map_err(StoreError::Other)?;
        self.receipts.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
}

impl MaintenanceLaunch for Store {
    fn open(&self, project: &str, _: Duration) -> Result<LaunchLease, String> {
        self.opens.fetch_add(1, Ordering::Relaxed);
        Ok(LaunchLease::new(
            [
                (
                    OsString::from("NIGHTLY_TEST_ROOT"),
                    self.root.as_os_str().to_owned(),
                ),
                (
                    OsString::from("NIGHTLY_TEST_PROJECT"),
                    OsString::from(project),
                ),
            ]
            .into(),
        ))
    }
}
