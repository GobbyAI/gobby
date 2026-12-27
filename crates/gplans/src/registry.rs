//! Access the shared plan registry within the caller's database transaction.

use chrono::{DateTime, SecondsFormat, Utc};
use gobby_core::postgres_pool::{FromRow, RowError, Transaction, TransactionError};
use serde_json::{Value, json};
use tokio_postgres::Row;
use uuid::Uuid;

/// Stored plan metadata. The plan text is held in the owning checkout.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanRecord {
    pub id: Uuid,
    pub project_id: Uuid,
    pub plan_id: String,
    pub plan_path: String,
    pub plan_hash: Option<String>,
    pub plan_kind: String,
    pub state: String,
    pub root_task_ref: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub archived_at: Option<DateTime<Utc>>,
}

impl PlanRecord {
    /// The MCP representation, with the same datetime precision as Python's datetime response.
    pub fn answer(&self) -> Value {
        let timestamp = |value: DateTime<Utc>| {
            let format = if value.timestamp_subsec_micros() == 0 {
                SecondsFormat::Secs
            } else {
                SecondsFormat::Micros
            };
            value.to_rfc3339_opts(format, false)
        };
        json!({
            "id": self.id.to_string(),
            "project_id": self.project_id.to_string(),
            "plan_id": self.plan_id,
            "plan_path": self.plan_path,
            "plan_hash": self.plan_hash,
            "plan_kind": self.plan_kind,
            "state": self.state,
            "root_task_ref": self.root_task_ref,
            "created_at": timestamp(self.created_at),
            "updated_at": timestamp(self.updated_at),
            "archived_at": self.archived_at.map(timestamp),
        })
    }
}

impl FromRow for PlanRecord {
    fn from_row(row: &Row) -> Result<Self, RowError> {
        Ok(Self {
            id: row.try_get("id")?,
            project_id: row.try_get("project_id")?,
            plan_id: row.try_get("plan_id")?,
            plan_path: row.try_get("plan_path")?,
            plan_hash: row.try_get("plan_hash")?,
            plan_kind: row.try_get("plan_kind")?,
            state: row.try_get("state")?,
            root_task_ref: row.try_get("root_task_ref")?,
            created_at: row.try_get("created_at")?,
            updated_at: row.try_get("updated_at")?,
            archived_at: row.try_get("archived_at")?,
        })
    }
}

#[derive(Debug, thiserror::Error)]
pub enum PlanReadError {
    #[error("plan ref must not be blank")]
    BlankRef,
    #[error(transparent)]
    Database(#[from] TransactionError),
}

/// Find the most recently updated row matching a plan ID or root task reference.
/// A project selector scopes the lookup when one is supplied.
pub async fn get_plan(
    tx: &Transaction<'_>,
    plan_id_or_ref: &str,
    project_id: Option<Uuid>,
) -> Result<Option<PlanRecord>, PlanReadError> {
    // Python str.strip also treats the four ASCII information separators as whitespace.
    let trimmed = plan_id_or_ref
        .trim_matches(|c: char| c.is_whitespace() || matches!(c, '\u{1c}'..='\u{1f}'));
    if trimmed.is_empty() {
        return Err(PlanReadError::BlankRef);
    }
    let root_ref = trimmed.strip_prefix('#').unwrap_or(trimmed);
    Ok(tx
        .query_opt_as(
            "SELECT * FROM plans
             WHERE (plan_id = $1 OR ltrim(root_task_ref, '#') = $2)
               AND ($3::uuid IS NULL OR project_id = $3)
             ORDER BY updated_at DESC
             LIMIT 1",
            &[&plan_id_or_ref, &root_ref, &project_id],
        )
        .await?)
}

/// List matching rows newest first, then by plan ID for equal timestamps.
pub async fn list_plans(
    tx: &Transaction<'_>,
    state: Option<&str>,
    plan_kind: Option<&str>,
    project_id: Option<Uuid>,
) -> Result<Vec<PlanRecord>, TransactionError> {
    tx.query_as(
        "SELECT * FROM plans
         WHERE ($1::text IS NULL OR state = $1)
           AND ($2::text IS NULL OR plan_kind = $2)
           AND ($3::uuid IS NULL OR project_id = $3)
         ORDER BY updated_at DESC, plan_id ASC",
        &[&state, &plan_kind, &project_id],
    )
    .await
}

#[derive(Debug, thiserror::Error)]
pub enum RegistrationError {
    #[error(transparent)]
    Database(#[from] TransactionError),
    #[error("plan registration conflict: {0}")]
    Conflict(String),
    #[error("plan {plan_id} is already registered to root task {root_task_ref}")]
    WrongRoot {
        plan_id: String,
        root_task_ref: String,
    },
    #[error("plan {0} is archived; pass reactivate=True to reactivate it")]
    Archived(String),
}

pub struct Registration<'a> {
    pub project_id: Uuid,
    pub plan_id: &'a str,
    pub plan_path: &'a str,
    pub plan_hash: &'a str,
    pub plan_kind: &'a str,
    pub root_task_ref: &'a str,
    pub reactivate: bool,
}

/// Re-register a matching active plan, or an archived plan with explicit permission.
/// The caller holds the fenced write transaction.
pub async fn register(
    tx: &Transaction<'_>,
    registration: Registration<'_>,
) -> Result<PlanRecord, RegistrationError> {
    let Registration {
        project_id,
        plan_id,
        plan_path,
        plan_hash,
        plan_kind,
        root_task_ref,
        reactivate,
    } = registration;
    let inserted = tx
        .query_opt_as(
            "INSERT INTO plans (id, project_id, plan_id, plan_path, plan_hash, plan_kind, state,
                                root_task_ref, archived_at)
             VALUES (gen_random_uuid(), $1, $2, $3, $4, $5, 'active', $6, NULL)
             ON CONFLICT (project_id, plan_id) DO UPDATE SET plan_path = excluded.plan_path,
                 plan_hash = excluded.plan_hash, plan_kind = excluded.plan_kind, state = 'active',
                 root_task_ref = excluded.root_task_ref, updated_at = excluded.updated_at,
                 archived_at = NULL
             WHERE ltrim(plans.root_task_ref, '#') = excluded.root_task_ref
               AND (plans.state != 'archived' OR $7)
             RETURNING *",
            &[
                &project_id,
                &plan_id,
                &plan_path,
                &plan_hash,
                &plan_kind,
                &root_task_ref,
                &reactivate,
            ],
        )
        .await?;
    if let Some(record) = inserted {
        return Ok(record);
    }
    let Some(existing) = tx
        .query_opt_as::<PlanRecord>(
            "SELECT * FROM plans WHERE project_id = $1 AND plan_id = $2",
            &[&project_id, &plan_id],
        )
        .await?
    else {
        return Err(RegistrationError::Conflict(plan_id.to_owned()));
    };
    if existing.root_task_ref.trim_start_matches('#') != root_task_ref {
        return Err(RegistrationError::WrongRoot {
            plan_id: plan_id.to_owned(),
            root_task_ref: existing.root_task_ref,
        });
    }
    Err(RegistrationError::Archived(plan_id.to_owned()))
}

/// Refresh a locked row only on hash drift, preserving its timestamp otherwise.
pub async fn set_hash(
    tx: &Transaction<'_>,
    record: PlanRecord,
    hash: &str,
) -> Result<(PlanRecord, bool), TransactionError> {
    if record.plan_hash.as_deref() == Some(hash) {
        return Ok((record, false));
    }
    let row = tx
        .query_one(
            "UPDATE plans SET plan_hash = $2, updated_at = date_trunc('second', now())
             WHERE id = $1 RETURNING *",
            &[&record.id, &hash],
        )
        .await?;
    Ok((PlanRecord::from_row(&row)?, true))
}

/// Archive a locked row at the relative plan path used by the checkout.
pub async fn archive(
    tx: &Transaction<'_>,
    record: &PlanRecord,
    path: &str,
) -> Result<PlanRecord, TransactionError> {
    let row = tx
        .query_one(
            "UPDATE plans SET state = 'archived', plan_path = $2,
                              archived_at = date_trunc('second', now()),
                              updated_at = date_trunc('second', now())
             WHERE id = $1 RETURNING *",
            &[&record.id, &path],
        )
        .await?;
    Ok(PlanRecord::from_row(&row)?)
}

pub async fn delete(tx: &Transaction<'_>, id: Uuid) -> Result<bool, TransactionError> {
    Ok(tx
        .execute("DELETE FROM plans WHERE id = $1", &[&id])
        .await?
        != 0)
}
