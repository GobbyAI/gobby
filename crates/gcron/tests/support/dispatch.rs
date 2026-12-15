use anyhow::{Context, Result};
use gobby_cron::admission::ManualAdmission;
use gobby_cron::executor::ActionResult;
use gobby_cron::model::{CronRun, RunStatus};
use gobby_cron::runs::Runs;
use gobby_cron::scheduler::{RunOutcome, Scheduler, SchedulerConfig};
use tokio_postgres::Client;
use uuid::Uuid;

use crate::support::{TestDb, fixed_now, seed_job};

pub struct DispatchFixture {
    pub db: TestDb,
    pub writer: Client,
    pub scheduler: Scheduler,
    pub machine: Uuid,
    pub job: Uuid,
}

impl DispatchFixture {
    pub async fn open(action: &str) -> Result<Option<Self>> {
        let Some(db) = TestDb::open().await? else {
            return Ok(None);
        };
        let mut writer = db.connect().await?;
        let user = Uuid::new_v4();
        let machine = Uuid::new_v4();
        writer
            .execute(
                "INSERT INTO users (id, email, name, password_hash)
                 VALUES ($1, 'dispatch@example.invalid', 'Cron dispatch fixture', 'fixture')",
                &[&user],
            )
            .await?;
        writer
            .execute(
                "INSERT INTO machines (id, owner_user_id) VALUES ($1, $2)",
                &[&machine, &user],
            )
            .await?;
        let job = Uuid::new_v4();
        seed_job(
            &writer,
            job,
            db.project,
            "dispatch-fixture",
            false,
            fixed_now(),
        )
        .await?;
        writer
            .execute(
                "UPDATE cron_jobs SET action_type = $2, action_config = '{}'::jsonb WHERE id = $1",
                &[&job, &action],
            )
            .await?;
        let mut scheduler = Scheduler::new(machine, Uuid::new_v4());
        scheduler.reconcile(&mut writer, fixed_now()).await?;
        Ok(Some(Self {
            db,
            writer,
            scheduler,
            machine,
            job,
        }))
    }

    pub async fn admit(&mut self) -> Result<Uuid> {
        let admission = self
            .scheduler
            .manual(
                &mut self.writer,
                self.db.project,
                self.job,
                &SchedulerConfig::default(),
                fixed_now(),
            )
            .await?;
        let ManualAdmission::Admitted(claim) = admission else {
            anyhow::bail!("expected the scheduler to admit the fixture run: {admission:?}");
        };
        Ok(Uuid::parse_str(&claim.run.id)?)
    }

    pub async fn run(&self, id: Uuid) -> Result<CronRun> {
        Runs::get(&self.db.client, self.db.project, id)
            .await?
            .context("expected the run to be visible from a separate connection")
    }
}

pub fn dispatched() -> RunOutcome {
    RunOutcome::Action(ActionResult {
        status: RunStatus::Dispatched,
        output: None,
        error: None,
    })
}
