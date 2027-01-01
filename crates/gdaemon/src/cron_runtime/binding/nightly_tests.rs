use super::*;
use crate::cron_runtime::test_support as cron_fixture;
use gobby_codeindex::jobs::nightly::production::{NightlyCron, Summary};
use gobby_cron::scheduler::Scheduler;
use serde_json::json;
use tokio::sync::mpsc;

const HANDLER: &str = "code-index:nightly-repair";

#[cfg(unix)]
mod dream_handoff;
#[cfg(unix)]
mod lease_loss;

#[tokio::test]
async fn nightly_claim_enters_the_native_producer_only_when_owned() -> Result<()> {
    let fixture = cron_fixture::TestDb::open()
        .await?
        .context("isolated PostgreSQL hub required")?;
    let machine = tests::machine(&fixture).await?;
    let home = tempfile::tempdir()?;
    let producer = Arc::new(NightlyCron::new(
        Arc::clone(&fixture.pool),
        home.path().to_owned(),
        fixture.url().to_owned(),
        machine.to_string(),
    ));
    for (names, expected_status, expected_message) in [
        (vec![], RunStatus::Completed, "legacy dispatcher"),
        (
            vec![HANDLER],
            RunStatus::Skipped,
            "Code index nightly repair skipped: no published config",
        ),
    ] {
        let job = Uuid::new_v4();
        cron_fixture::seed_job(
            &fixture.client,
            job,
            fixture.project,
            &format!("nightly-{job}"),
            false,
            Utc::now(),
        )
        .await?;
        fixture
            .client
            .execute(
                "UPDATE cron_jobs SET action_type = 'handler', action_config = $2, is_system = true
             WHERE id = $1",
                &[&job, &json!({"handler": HANDLER})],
            )
            .await?;

        let mut handlers = NativeCronHandlers::default();
        let producer = Arc::clone(&producer);
        handlers.register(HANDLER, move |claim, _, stop| {
            let producer = Arc::clone(&producer);
            async move {
                match producer.run(&claim.run.id, stop).await {
                    Ok(Summary::Completed(output)) => RunOutcome::Action(ActionResult {
                        status: RunStatus::Completed,
                        output: Some(output),
                        error: None,
                    }),
                    Ok(Summary::Skipped(output)) => RunOutcome::Action(ActionResult {
                        status: RunStatus::Skipped,
                        output: Some(output.to_owned()),
                        error: None,
                    }),
                    Err(error) => RunOutcome::Failed(error),
                }
            }
        })?;
        let (send, mut completed) = mpsc::unbounded_channel();
        let binding = CronBinding::new(
            Arc::clone(&fixture.pool),
            || {
                Ok(CronSettings {
                    scheduler: SchedulerConfig::default(),
                    running_timeout: Duration::from_secs(10),
                    shell_pipe_drain_grace: Duration::ZERO,
                    check_interval_seconds: 1,
                    cleanup_after_days: 7,
                })
            },
            |_, _, _, _| async {
                Some(RunOutcome::Action(ActionResult {
                    status: RunStatus::Completed,
                    output: Some("legacy dispatcher".into()),
                    error: None,
                }))
            },
            move |id| {
                let send = send.clone();
                async move {
                    let _ = send.send(id);
                }
            },
        )
        .with_native_handlers(names, Some(Arc::new(handlers)));
        let lease = CronLease::new(
            Arc::new(binding),
            CronRuntime {
                scheduler: Scheduler::new(machine, Uuid::new_v4()),
            },
            false,
            &WriteFence::new("cron-job-fence", 1),
        )?;
        lease.recover().await?;
        let ManualAdmission::Admitted(claim) = lease.manual(fixture.project, job).await? else {
            anyhow::bail!("expected the nightly claim");
        };
        let run_id = claim.run.id.parse::<Uuid>()?;
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(8), completed.recv()).await?,
            Some(run_id)
        );
        let run = Runs::get(&fixture.client, fixture.project, run_id)
            .await?
            .context("nightly run receipt")?;
        lease.stop(LEASE_LOSS_BOUND).await;
        assert_eq!(run.status, expected_status, "{:?}", run.error);
        assert_eq!(run.output.as_deref(), Some(expected_message));
    }
    drop(producer);
    fixture.close().await
}
