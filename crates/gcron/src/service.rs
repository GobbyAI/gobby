use gobby_core::domain_error::{DomainError, DomainErrorClass as Class};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use tokio_postgres::Client;
use uuid::Uuid;

use crate::jobs::{Jobs, NewJob, parse_patch_time, storage_error};
use crate::model::ActionType;
use crate::model::CronJob;
use crate::schedule::ScheduleType;

#[derive(Deserialize)]
pub(crate) struct CreateJob {
    name: String,
    display_name: Option<String>,
    description: Option<String>,
    #[serde(default = "cron_schedule")]
    schedule_type: ScheduleType,
    cron_expr: Option<String>,
    interval_seconds: Option<i32>,
    run_at: Option<String>,
    timezone: Option<String>,
    pub(crate) action_type: ActionType,
    #[serde(default)]
    action_config: Map<String, Value>,
}

fn cron_schedule() -> ScheduleType {
    ScheduleType::Cron
}

impl CreateJob {
    pub(crate) fn into_new(self, project_id: Uuid) -> Result<NewJob, DomainError> {
        if self.action_type == ActionType::Handler {
            return Err(DomainError::new(
                Class::Validation,
                "Invalid cron action type",
            ));
        }
        self.into_operator_job(project_id)
    }

    pub(crate) fn into_operator_job(self, project_id: Uuid) -> Result<NewJob, DomainError> {
        Ok(NewJob {
            project_id,
            name: self.name,
            display_name: self.display_name,
            description: self.description,
            schedule_type: self.schedule_type,
            cron_expr: self.cron_expr,
            interval_seconds: self.interval_seconds,
            run_at: parse_patch_time(&json!(self.run_at))?,
            timezone: self.timezone.unwrap_or_default(),
            action_type: self.action_type,
            action_config: self.action_config,
            enabled: true,
        })
    }
}

pub async fn resolve_job(
    db: &Client,
    project: Uuid,
    id_or_name: &str,
) -> Result<Option<CronJob>, DomainError> {
    Jobs::get(db, project, id_or_name).await
}

pub(crate) async fn project_exists(db: &Client, id: Uuid) -> Result<bool, DomainError> {
    db.query_opt("SELECT id FROM projects WHERE id = $1", &[&id])
        .await
        .map(|row| row.is_some())
        .map_err(storage_error)
}

pub(crate) async fn resolve_pipeline_task(
    db: &Client,
    input: &mut NewJob,
) -> Result<(), DomainError> {
    if input.action_type != ActionType::Pipeline {
        return Ok(());
    }
    let Some(reference) = input
        .action_config
        .get_mut("inputs")
        .and_then(Value::as_object_mut)
        .and_then(|inputs| inputs.get_mut("task_id"))
    else {
        return Ok(());
    };
    let Some(raw) = reference.as_str().filter(|raw| {
        raw.starts_with('#') || (!raw.is_empty() && raw.bytes().all(|byte| byte.is_ascii_digit()))
    }) else {
        return Ok(());
    };
    let seq: i32 = raw
        .strip_prefix('#')
        .unwrap_or(raw)
        .trim()
        .parse()
        .ok()
        .filter(|seq| *seq > 0)
        .ok_or_else(|| {
            DomainError::new(Class::Validation, "Invalid cron pipeline task reference")
        })?;
    let row = db
        .query_opt(
            "SELECT id::text FROM tasks WHERE project_id = $1 AND seq_num = $2",
            &[&input.project_id, &seq],
        )
        .await
        .map_err(storage_error)?
        .ok_or_else(|| DomainError::new(Class::Missing, "Cron pipeline task not found"))?;
    let id: String = row.try_get(0).map_err(storage_error)?;
    *reference = json!(id);
    Ok(())
}

pub(crate) async fn display_projects<'a>(
    db: &Client,
    jobs: impl IntoIterator<Item = &'a CronJob>,
) -> Result<BTreeMap<String, String>, DomainError> {
    let ids: Vec<_> = jobs
        .into_iter()
        .filter_map(|job| job.name.strip_prefix("gobby:"))
        .flat_map(|name| name.split(':'))
        .filter_map(|part| Uuid::parse_str(part).ok())
        .collect();
    if ids.is_empty() {
        return Ok(BTreeMap::new());
    }
    let rows = db
        .query("SELECT id, name FROM projects WHERE id = ANY($1)", &[&ids])
        .await
        .map_err(storage_error)?;
    rows.into_iter()
        .map(|row| {
            let id: Uuid = row.try_get(0).map_err(storage_error)?;
            let name = row.try_get(1).map_err(storage_error)?;
            Ok((id.to_string(), name))
        })
        .collect()
}
