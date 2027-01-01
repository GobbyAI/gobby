//! Expansion rows shared with the Python worker until the expansion cutover.

use chrono::{DateTime, SecondsFormat, Utc};
use gobby_core::postgres_pool::{FromRow, Pool, RowError, Transaction, TransactionError};
use serde::Serialize;
use serde_json::{Value, json};
use tokio_postgres::Row;
use tokio_postgres::types::{FromSql, Type};
use uuid::Uuid;

mod output;
pub use output::{append_log, list_for_task, mark_applying, save_apply_result};

/// The status stored on an expansion run.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ExpansionStatus {
    Pending,
    Running,
    Compiled,
    Applying,
    Completed,
    Failed,
    Cancelled,
}

impl ExpansionStatus {
    /// A final run status.
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }
}

impl<'a> FromSql<'a> for ExpansionStatus {
    fn from_sql(
        ty: &Type,
        raw: &'a [u8],
    ) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        Ok(match <&str>::from_sql(ty, raw)? {
            "pending" => Self::Pending,
            "running" => Self::Running,
            "compiled" => Self::Compiled,
            "applying" => Self::Applying,
            "completed" => Self::Completed,
            "failed" => Self::Failed,
            "cancelled" => Self::Cancelled,
            _ => return Err("unrecognized expansion status".into()),
        })
    }

    fn accepts(ty: &Type) -> bool {
        *ty == Type::TEXT
    }
}

/// Durable expansion input, progress, and output.
pub struct ExpansionRun {
    pub id: Uuid,
    pub parent_task_id: Uuid,
    pub project_id: Uuid,
    pub triggering_session_id: Option<Uuid>,
    pub status: ExpansionStatus,
    pub input_source: String,
    pub plan_file: Option<String>,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub options: Option<Value>,
    pub compiled_spec: Option<Value>,
    pub qa_result: Option<Value>,
    pub task_id_map: Option<Value>,
    pub created_task_ids: Option<Value>,
    pub error: Option<String>,
    pub logs: Option<Value>,
    pub checkpoints: Option<Value>,
    pub started_at: Option<DateTime<Utc>>,
    pub completed_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl FromRow for ExpansionRun {
    fn from_row(row: &Row) -> Result<Self, RowError> {
        let decode = |field| -> Result<Option<Value>, RowError> {
            Ok(row.try_get::<_, Option<Value>>(field)?.filter(json_truthy))
        };
        Ok(Self {
            id: row.try_get("id")?,
            parent_task_id: row.try_get("parent_task_id")?,
            project_id: row.try_get("project_id")?,
            triggering_session_id: row.try_get("triggering_session_id")?,
            status: row.try_get("status")?,
            input_source: row.try_get("input_source")?,
            plan_file: row.try_get("plan_file")?,
            provider: row.try_get("provider")?,
            model: row.try_get("model")?,
            options: decode("options_json")?,
            compiled_spec: decode("compiled_spec_json")?,
            qa_result: decode("qa_result_json")?,
            task_id_map: decode("task_id_map_json")?,
            created_task_ids: decode("created_task_ids_json")?,
            error: row.try_get("error")?,
            logs: decode("logs_json")?,
            checkpoints: decode("checkpoints_json")?,
            started_at: row.try_get("started_at")?,
            completed_at: row.try_get("completed_at")?,
            created_at: row.try_get("created_at")?,
            updated_at: row.try_get("updated_at")?,
        })
    }
}

impl ExpansionRun {
    /// The shared MCP and completion summary, including compiled-spec counts.
    pub fn summarize(&self) -> Value {
        let count = |member| match self
            .compiled_spec
            .as_ref()
            .and_then(|spec| spec.get(member))
        {
            Some(Value::Array(items)) => items.len(),
            Some(Value::Object(items)) => items.len(),
            Some(Value::String(text)) => text.chars().count(),
            _ => 0,
        };
        json!({
            "run_id": self.id,
            "id": self.id,
            "parent_task_id": self.parent_task_id,
            "project_id": self.project_id,
            "triggering_session_id": self.triggering_session_id,
            "status": self.status,
            "input_source": self.input_source,
            "plan_file": self.plan_file,
            "provider": self.provider,
            "model": self.model,
            "options": self.options,
            "compiled_spec": self.compiled_spec,
            "qa_result": self.qa_result,
            "task_id_map": self.task_id_map,
            "created_task_ids": self.created_task_ids,
            "error": self.error,
            "logs": self.logs,
            "checkpoints": self.checkpoints,
            "started_at": self.started_at.map(timestamp),
            "completed_at": self.completed_at.map(timestamp),
            "created_at": timestamp(self.created_at),
            "updated_at": timestamp(self.updated_at),
            "compiled_summary": {
                "phase_count": count("phases"),
                "task_count": count("tasks"),
                "dependency_count": count("dependencies"),
            }
        })
    }

    /// Completion payload for a waiter, including a committed compile-only result.
    pub fn completion(&self) -> Option<Value> {
        let compile_only = self.status == ExpansionStatus::Compiled
            && self
                .options
                .as_ref()
                .and_then(|options| options.get("auto_apply"))
                .and_then(Value::as_bool)
                == Some(false);
        (self.status.is_terminal() || compile_only).then(|| {
            let mut result = json!({"status": self.status, "run": self.summarize()});
            if self.status == ExpansionStatus::Failed
                && let Some(error) = &self.error
            {
                result["error"] = json!(error);
            }
            result
        })
    }
}

/// Python truthiness for the JSON values stored by either backend.
pub fn json_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64() != Some(0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(value) => !value.is_empty(),
        Value::Object(value) => !value.is_empty(),
    }
}

fn timestamp(value: DateTime<Utc>) -> String {
    let precision = if value.timestamp_subsec_micros() == 0 {
        SecondsFormat::Secs
    } else {
        SecondsFormat::Micros
    };
    value.to_rfc3339_opts(precision, false)
}

/// Get the row by its expansion run ID inside the caller's transaction.
pub async fn get(tx: &Transaction<'_>, id: Uuid) -> Result<Option<ExpansionRun>, TransactionError> {
    tx.query_opt_as("SELECT * FROM expansion_runs WHERE id = $1", &[&id])
        .await
}

/// Get the newest expansion run for a resolved task ID.
pub async fn get_latest_for_task(
    tx: &Transaction<'_>,
    parent_task_id: Uuid,
) -> Result<Option<ExpansionRun>, TransactionError> {
    tx.query_opt_as(
        "SELECT * FROM expansion_runs WHERE parent_task_id = $1 ORDER BY created_at DESC LIMIT 1",
        &[&parent_task_id],
    )
    .await
}

/// Save QA on an existing run in any state and return the committed row.
pub async fn save_qa_result(
    pool: &Pool,
    id: Uuid,
    qa_result: &Value,
) -> Result<Option<ExpansionRun>, TransactionError> {
    pool.fenced_transaction(None, async |tx| {
        tx.query_opt_as(
            "UPDATE expansion_runs SET qa_result_json = $2, updated_at = NOW()
             WHERE id = $1 RETURNING *",
            &[&id, &qa_result],
        )
        .await
    })
    .await
}

/// Fail stale running and applying rows. PostgreSQL checks both predicates again on a row
/// changed while the update waited for it. Only the expansion rows are locked by the update.
/// The returned rows are suitable for publication because the fenced transaction has committed.
pub async fn cleanup_stale_runs(
    pool: &Pool,
    timeout_minutes: i32,
    parent_task_id: Option<Uuid>,
) -> Result<Vec<ExpansionRun>, TransactionError> {
    pool.fenced_transaction(None, async |tx| {
        cleanup_stale_runs_in(tx, timeout_minutes, parent_task_id).await
    })
    .await
}

/// [`cleanup_stale_runs`] in the caller's transaction. Publish the returned rows only after
/// that transaction has committed.
pub async fn cleanup_stale_runs_in(
    tx: &Transaction<'_>,
    timeout_minutes: i32,
    parent_task_id: Option<Uuid>,
) -> Result<Vec<ExpansionRun>, TransactionError> {
    let error = format!("Expansion run exceeded stale timeout ({timeout_minutes}m)");
    tx.query_as(
        "UPDATE expansion_runs
         SET status = 'failed', error = $1, completed_at = NOW(), updated_at = NOW()
         WHERE status IN ('running', 'applying')
           AND NOT COALESCE(checkpoints_json ? 'compile_prepare', false)
           AND updated_at < NOW() - make_interval(mins => $2)
           AND ($3::uuid IS NULL OR parent_task_id = $3)
         RETURNING *",
        &[&error, &timeout_minutes, &parent_task_id],
    )
    .await
}
