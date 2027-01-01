//! The nightly memory dream as a native cron handler.

use anyhow::{Context, Result};
use chrono::Utc;
use gobby_core::family::FamilyContext;
use gobby_core::postgres_pool::Pool;
use gobby_core::project::{PERSONAL_PROJECT_ID, find_project_root, read_project_id};
use gobby_cron::executor::ActionResult;
use gobby_cron::jobs::{Jobs, NewJob};
use gobby_cron::model::{ActionType, RunStatus};
use gobby_cron::schedule::ScheduleType;
use gobby_cron::scheduler::RunOutcome;
use gobby_memory::MemoryFamily;
use gobby_memory::dream::DreamServiceConfig;
use serde_json::Value;
use uuid::Uuid;

use super::NativeCronHandlers;

pub(crate) const HANDLER: &str = "memory.dream";
pub(super) const JOB_NAME: &str = "gobby:memory-dream";
const DESCRIPTION: &str = "Scheduled memory dream review and consolidation";

pub(crate) fn register(
    handlers: &mut NativeCronHandlers,
    family: &'static MemoryFamily,
) -> Result<()> {
    handlers.register(HANDLER, move |_, _, mut stop| async move {
        // The runner only signals a lost lease or a timeout. Dropping the dream ends its job.
        let result = tokio::select! {
            biased;
            _ = stop.wait_for(|stopping| *stopping) => {
                return RunOutcome::Failed("the nightly memory dream was stopped".into());
            }
            result = family.run_nightly_dream() => result,
        };
        match result {
            Ok(output) => RunOutcome::Action(ActionResult {
                status: RunStatus::Completed,
                output: Some(output),
                error: None,
            }),
            Err(error) => RunOutcome::Failed(error.to_string()),
        }
    })
}

pub(super) async fn reconcile_at_start(pool: &Pool, context: &FamilyContext) -> Result<()> {
    let epoch = context.config_epoch();
    let settings = DreamServiceConfig::from_epoch(&epoch);
    let schedule = epoch
        .active_values
        .get("memory.dream.schedule_cron")
        .and_then(Value::as_str)
        .unwrap_or("0 2 * * *");
    let project = std::env::current_dir()
        .ok()
        .and_then(|cwd| find_project_root(&cwd))
        .and_then(|root| read_project_id(&root).ok())
        .and_then(|id| Uuid::parse_str(&id).ok())
        .map_or_else(|| Uuid::parse_str(PERSONAL_PROJECT_ID), Ok)?;
    let action_config = if settings.enabled {
        settings.nightly_action_config()?
    } else {
        Value::Null
    };
    reconcile_job(pool, project, settings.enabled, schedule, &action_config).await
}

pub(super) async fn reconcile_job(
    pool: &Pool,
    project: Uuid,
    enabled: bool,
    schedule: &str,
    action_config: &Value,
) -> Result<()> {
    let action_config = if enabled {
        action_config
            .as_object()
            .context("nightly dream action config")?
            .clone()
    } else {
        Default::default()
    };
    Jobs::reconcile_system_handler(
        pool,
        NewJob {
            project_id: project,
            name: JOB_NAME.into(),
            display_name: None,
            description: Some(DESCRIPTION.into()),
            schedule_type: ScheduleType::Cron,
            cron_expr: Some(schedule.into()),
            interval_seconds: None,
            run_at: None,
            timezone: String::new(),
            action_type: ActionType::Handler,
            action_config,
            enabled,
        },
        Utc::now(),
    )
    .await?;
    Ok(())
}
