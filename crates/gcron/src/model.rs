use chrono::{DateTime, SecondsFormat, Timelike, Utc};
use gobby_core::domain_error::DomainError;
use serde::de::{
    DeserializeOwned,
    value::{Error as DeserializeError, StrDeserializer},
};
use serde::{Deserialize, Serialize, Serializer};
use serde_json::{Map, Value, json};
use tokio_postgres::Row;
use uuid::Uuid;

use crate::jobs::storage_error;
use crate::schedule::{ScheduleSpec, ScheduleType};

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionType {
    AgentSpawn,
    Pipeline,
    Shell,
    Handler,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    #[default]
    Pending,
    Running,
    Completed,
    Failed,
    Skipped,
    Dispatched,
    Interrupted,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ChildType {
    AgentRun,
    PipelineExecution,
}

/// Stored Cron job and its full response representation.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct CronJob {
    pub id: String,
    pub project_id: String,
    pub name: String,
    pub display_name: Option<String>,
    pub description: Option<String>,
    pub schedule_type: ScheduleType,
    pub cron_expr: Option<String>,
    pub interval_seconds: Option<i64>,
    #[serde(serialize_with = "serialize_optional_time")]
    pub run_at: Option<DateTime<Utc>>,
    #[serde(default = "default_timezone")]
    pub timezone: String,
    pub action_type: ActionType,
    #[serde(default)]
    pub action_config: Map<String, Value>,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    #[serde(default)]
    pub is_system: bool,
    #[serde(serialize_with = "serialize_optional_time")]
    pub next_run_at: Option<DateTime<Utc>>,
    #[serde(serialize_with = "serialize_optional_time")]
    pub last_run_at: Option<DateTime<Utc>>,
    pub last_status: Option<String>,
    #[serde(default)]
    pub consecutive_failures: i64,
    #[serde(serialize_with = "serialize_time")]
    pub created_at: DateTime<Utc>,
    #[serde(serialize_with = "serialize_time")]
    pub updated_at: DateTime<Utc>,
}

impl CronJob {
    pub(crate) fn from_row(row: &Row) -> Result<Self, DomainError> {
        let timezone = column::<Option<String>>(row, "timezone")?
            .filter(|zone| !zone.is_empty())
            .unwrap_or_else(default_timezone);
        let config: Value = column(row, "action_config")?;
        let action_config = if config.is_null() {
            Map::new()
        } else {
            serde_json::from_value(config).map_err(DomainError::internal)?
        };
        Ok(Self {
            id: column::<Uuid>(row, "id")?.to_string(),
            project_id: column::<Uuid>(row, "project_id")?.to_string(),
            name: column(row, "name")?,
            display_name: column(row, "display_name")?,
            description: column(row, "description")?,
            schedule_type: stored_enum(column(row, "schedule_type")?)?,
            cron_expr: column(row, "cron_expr")?,
            interval_seconds: column::<Option<i32>>(row, "interval_seconds")?.map(i64::from),
            run_at: column(row, "run_at")?,
            timezone,
            action_type: stored_enum(column(row, "action_type")?)?,
            action_config,
            enabled: column::<Option<bool>>(row, "enabled")?.unwrap_or_default(),
            is_system: column(row, "is_system")?,
            next_run_at: column(row, "next_run_at")?,
            last_run_at: column(row, "last_run_at")?,
            last_status: column(row, "last_status")?,
            consecutive_failures: i64::from(
                column::<Option<i32>>(row, "consecutive_failures")?.unwrap_or_default(),
            ),
            created_at: column(row, "created_at")?,
            updated_at: column(row, "updated_at")?,
        })
    }

    pub fn schedule(&self) -> ScheduleSpec<'_> {
        ScheduleSpec {
            kind: self.schedule_type,
            expression: self.cron_expr.as_deref(),
            interval_seconds: self.interval_seconds,
            run_at: self.run_at,
            timezone: &self.timezone,
            enabled: self.enabled,
        }
    }

    pub fn to_brief(&self) -> Value {
        json!({
            "id": self.id,
            "name": self.name,
            "display_name": self.display_name,
            "schedule_type": self.schedule_type,
            "cron_expr": self.cron_expr,
            "interval_seconds": self.interval_seconds,
            "action_type": self.action_type,
            "enabled": self.enabled,
            "is_system": self.is_system,
            "next_run_at": self.next_run_at.as_ref().map(wire_time),
            "last_status": self.last_status,
            "consecutive_failures": self.consecutive_failures
        })
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct CronRunChild {
    #[serde(rename = "type")]
    pub kind: ChildType,
    pub id: String,
    pub status: Option<String>,
    pub terminal: bool,
    pub missing: bool,
}

/// Stored execution state. Child status is hydrated by the run repository.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct CronRun {
    pub id: String,
    pub cron_job_id: String,
    pub machine_id: String,
    #[serde(serialize_with = "serialize_time")]
    pub triggered_at: DateTime<Utc>,
    #[serde(serialize_with = "serialize_optional_time")]
    pub started_at: Option<DateTime<Utc>>,
    #[serde(serialize_with = "serialize_optional_time")]
    pub completed_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub status: RunStatus,
    pub output: Option<String>,
    pub error: Option<String>,
    pub agent_run_id: Option<String>,
    pub pipeline_execution_id: Option<String>,
    pub scheduler_owner: Option<String>,
    pub child: Option<CronRunChild>,
    #[serde(serialize_with = "serialize_time")]
    pub created_at: DateTime<Utc>,
}

impl CronRun {
    pub(crate) fn from_row(row: &Row) -> Result<Self, DomainError> {
        let status = column::<Option<&str>>(row, "status")?.filter(|status| !status.is_empty());
        Ok(Self {
            id: column::<Uuid>(row, "id")?.to_string(),
            cron_job_id: column::<Uuid>(row, "cron_job_id")?.to_string(),
            machine_id: column::<Uuid>(row, "machine_id")?.to_string(),
            triggered_at: column(row, "triggered_at")?,
            started_at: column(row, "started_at")?,
            completed_at: column(row, "completed_at")?,
            status: status.map(stored_enum).transpose()?.unwrap_or_default(),
            output: column(row, "output")?,
            error: column(row, "error")?,
            agent_run_id: column::<Option<Uuid>>(row, "agent_run_id")?.map(|id| id.to_string()),
            pipeline_execution_id: column::<Option<Uuid>>(row, "pipeline_execution_id")?
                .map(|id| id.to_string()),
            scheduler_owner: column(row, "scheduler_owner")?,
            child: None,
            created_at: column(row, "created_at")?,
        })
    }

    pub fn to_brief(&self) -> Value {
        json!({
            "id": self.id,
            "cron_job_id": self.cron_job_id,
            "machine_id": self.machine_id,
            "status": self.status,
            "started_at": self.started_at.as_ref().map(wire_time),
            "completed_at": self.completed_at.as_ref().map(wire_time),
            "error": self.error,
            "agent_run_id": self.agent_run_id,
            "pipeline_execution_id": self.pipeline_execution_id,
            "scheduler_owner": self.scheduler_owner,
            "child": self.child
        })
    }
}

fn column<'a, T: tokio_postgres::types::FromSql<'a>>(
    row: &'a Row,
    key: &str,
) -> Result<T, DomainError> {
    row.try_get(key).map_err(storage_error)
}

fn stored_enum<T: DeserializeOwned>(raw: &str) -> Result<T, DomainError> {
    T::deserialize(StrDeserializer::<DeserializeError>::new(raw)).map_err(DomainError::internal)
}

fn default_enabled() -> bool {
    true
}

fn default_timezone() -> String {
    "UTC".to_owned()
}

pub(crate) fn wire_time(time: &DateTime<Utc>) -> String {
    let precision = if time.nanosecond() == 0 {
        SecondsFormat::Secs
    } else {
        SecondsFormat::Micros
    };
    time.to_rfc3339_opts(precision, false)
}

fn serialize_time<S: Serializer>(time: &DateTime<Utc>, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&wire_time(time))
}

fn serialize_optional_time<S: Serializer>(
    time: &Option<DateTime<Utc>>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    time.as_ref().map(wire_time).serialize(serializer)
}
