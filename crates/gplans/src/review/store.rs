//! PostgreSQL persistence shared with the Python review evidence store.

use chrono::{DateTime, SecondsFormat, Utc};
use gobby_core::postgres_pool::{Transaction, TransactionError};
use serde_json::{Value, json};
use tokio_postgres::Row;
use uuid::Uuid;

use super::{EvidenceError, SectionHash};

pub const MAX_LIST_LIMIT: i64 = 500;

/// Bounded summary rows. Snapshot bytes and review results are excluded at the query boundary.
pub async fn list_recent(
    tx: &Transaction<'_>,
    project: Uuid,
    path: Option<&str>,
    live: bool,
    limit: i64,
) -> Result<Vec<Value>, TransactionError> {
    tx.query(
        "SELECT evidence_id, plan_path, round_number, session_id, task_id, stage,
                CASE WHEN expired_at IS NOT NULL THEN 'expired'
                     WHEN finalized_at IS NOT NULL THEN 'finalized' ELSE 'live' END AS state,
                lease_expires_at, manifest_state, lesson_mint_status, created_at
         FROM plan_review_evidence
         WHERE project_id = $1 AND ($2::text IS NULL OR plan_path = $2)
           AND (NOT $3 OR (expired_at IS NULL AND finalized_at IS NULL))
         ORDER BY created_at DESC, evidence_id LIMIT $4",
        &[&project, &path, &live, &limit.clamp(1, MAX_LIST_LIMIT)],
    )
    .await?
    .iter()
    .map(|row| {
        let session: Option<Uuid> = row.try_get("session_id")?;
        let lease: Option<DateTime<Utc>> = row.try_get("lease_expires_at")?;
        let created: DateTime<Utc> = row.try_get("created_at")?;
        Ok(json!({
            "evidence_id": row.try_get::<_, Uuid>("evidence_id")?,
            "plan_path": row.try_get::<_, &str>("plan_path")?,
            "round": row.try_get::<_, i32>("round_number")?,
            "binding_kind": if session.is_some() { "session" } else { "task+stage" },
            "session_id": session,
            "task_id": row.try_get::<_, Option<Uuid>>("task_id")?,
            "stage": row.try_get::<_, Option<&str>>("stage")?,
            "state": row.try_get::<_, &str>("state")?,
            "lease_expires_at": lease.map(evidence_timestamp),
            "manifest_state": row.try_get::<_, Option<&str>>("manifest_state")?,
            "lesson_mint_status": row.try_get::<_, Option<&str>>("lesson_mint_status")?,
            "created_at": evidence_timestamp(created),
        }))
    })
    .collect()
}

fn evidence_timestamp(value: DateTime<Utc>) -> String {
    let precision = if value.timestamp_subsec_nanos() == 0 {
        SecondsFormat::Secs
    } else {
        SecondsFormat::Micros
    };
    value.to_rfc3339_opts(precision, false)
}

#[derive(Debug)]
pub struct ReviewEvidence {
    pub id: Uuid,
    pub project_id: Uuid,
    pub plan_path: String,
    pub source_plan_path: Option<String>,
    pub plan_hash: String,
    pub sections: Vec<SectionHash>,
    pub snapshot: Vec<u8>,
    pub round_number: i32,
    pub session_id: Option<Uuid>,
    pub task_id: Option<Uuid>,
    pub stage: Option<String>,
    pub writer_session_id: Option<Uuid>,
    pub coordinator_session_id: Option<Uuid>,
    pub lease_expires_at: Option<DateTime<Utc>>,
    pub finalized_at: Option<DateTime<Utc>>,
    pub expired_at: Option<DateTime<Utc>>,
    pub round_result: Option<Value>,
    pub approval_result: Option<Value>,
    pub lesson_mint_status: Option<String>,
    pub lesson_mint_detail: Option<Value>,
    pub manifest_state: Option<String>,
    pub manifest_digest: Option<String>,
    pub manifest_payload: Option<Value>,
    pub manifest_result: Option<Value>,
}

impl ReviewEvidence {
    fn from_row(row: Row) -> Result<Self, EvidenceError> {
        let sections: Value = row.try_get("section_manifest")?;
        let sections = serde_json::from_value(sections).map_err(|_| {
            EvidenceError::refusal(
                "invalid_evidence_row",
                "stored review section manifest is invalid",
            )
        })?;
        Ok(Self {
            id: row.try_get("evidence_id")?,
            project_id: row.try_get("project_id")?,
            plan_path: row.try_get("plan_path")?,
            source_plan_path: row.try_get("source_plan_path")?,
            plan_hash: row.try_get("plan_hash")?,
            sections,
            snapshot: row.try_get("snapshot")?,
            round_number: row.try_get("round_number")?,
            session_id: row.try_get("session_id")?,
            task_id: row.try_get("task_id")?,
            stage: row.try_get("stage")?,
            writer_session_id: row.try_get("static_writer_session_id")?,
            coordinator_session_id: row.try_get("static_coordinator_session_id")?,
            lease_expires_at: row.try_get("lease_expires_at")?,
            finalized_at: row.try_get("finalized_at")?,
            expired_at: row.try_get("expired_at")?,
            round_result: row.try_get("round_result")?,
            approval_result: row.try_get("approval_result")?,
            lesson_mint_status: row.try_get("lesson_mint_status")?,
            lesson_mint_detail: row.try_get("lesson_mint_detail")?,
            manifest_state: row.try_get("manifest_state")?,
            manifest_digest: row.try_get("manifest_digest")?,
            manifest_payload: row.try_get("manifest_payload")?,
            manifest_result: row.try_get("manifest_result")?,
        })
    }

    pub fn bound(&self) -> bool {
        self.writer_session_id.is_some() && self.coordinator_session_id.is_some()
    }

    pub fn live(&self) -> bool {
        self.finalized_at.is_none() && self.expired_at.is_none()
    }

    pub fn prepared_answer(&self) -> Value {
        json!({
            "ok": true,
            "evidence_id": self.id.to_string(),
            "plan_hash": self.plan_hash,
            "sections": self.sections
        })
    }
}

/// Record the publication intent before replacing the plan. Pending hashes live in the
/// nullable result slot until the applied result replaces them.
pub async fn begin_manifest_apply(
    tx: &Transaction<'_>,
    record: &ReviewEvidence,
    digest: &str,
    payload: &Value,
    hashes: &Value,
) -> Result<(), EvidenceError> {
    tx.execute(
        "UPDATE plan_review_evidence SET manifest_state = 'pending', manifest_digest = $2,
                manifest_payload = $3, round_result = $3, manifest_result = $4
         WHERE evidence_id = $1",
        &[&record.id, &digest, payload, hashes],
    )
    .await?;
    Ok(())
}

pub async fn revoke_manifest_intent(
    tx: &Transaction<'_>,
    record: &ReviewEvidence,
) -> Result<(), EvidenceError> {
    tx.execute(
        "UPDATE plan_review_evidence SET manifest_state = 'revoked', round_result = NULL
         WHERE evidence_id = $1 AND manifest_state = 'pending'
           AND finalized_at IS NULL AND expired_at IS NULL",
        &[&record.id],
    )
    .await?;
    Ok(())
}

pub async fn complete_manifest_apply(
    tx: &Transaction<'_>,
    record: &ReviewEvidence,
    result: &Value,
) -> Result<(), EvidenceError> {
    tx.execute(
        "UPDATE plan_review_evidence SET manifest_state = 'applied', manifest_result = $2,
                manifest_applied_at = now() WHERE evidence_id = $1",
        &[&record.id, result],
    )
    .await?;
    Ok(())
}

/// Acquire the same per-plan transaction lock as Python, before taking evidence row locks.
pub async fn lock_plan(
    tx: &Transaction<'_>,
    project: Uuid,
    path: &str,
) -> Result<(), EvidenceError> {
    let key = format!("plan_review_evidence:{project}:{path}");
    tx.query_one("SELECT pg_advisory_xact_lock(hashtext($1))", &[&key])
        .await?;
    Ok(())
}

/// Project filtering makes an inaccessible evidence ID indistinguishable from a missing one.
pub async fn evidence(
    tx: &Transaction<'_>,
    project: Uuid,
    id: Uuid,
    lock: bool,
) -> Result<ReviewEvidence, EvidenceError> {
    let statement = if lock {
        "SELECT * FROM plan_review_evidence WHERE project_id = $1 AND evidence_id = $2 FOR UPDATE"
    } else {
        "SELECT * FROM plan_review_evidence WHERE project_id = $1 AND evidence_id = $2"
    };
    tx.query_opt(statement, &[&project, &id])
        .await?
        .map(ReviewEvidence::from_row)
        .transpose()?
        .ok_or_else(EvidenceError::not_found)
}

pub async fn attempts(
    tx: &Transaction<'_>,
    project: Uuid,
    path: &str,
) -> Result<Vec<ReviewEvidence>, EvidenceError> {
    tx.query(
        "SELECT * FROM plan_review_evidence WHERE project_id = $1 AND plan_path = $2
         ORDER BY round_number, created_at, evidence_id",
        &[&project, &path],
    )
    .await?
    .into_iter()
    .map(ReviewEvidence::from_row)
    .collect()
}

pub async fn previous_finalized(
    tx: &Transaction<'_>,
    current: &ReviewEvidence,
) -> Result<Option<ReviewEvidence>, EvidenceError> {
    tx.query_opt(
        "SELECT * FROM plan_review_evidence WHERE project_id = $1 AND plan_path = $2
           AND round_number < $3 AND finalized_at IS NOT NULL AND expired_at IS NULL
         ORDER BY round_number DESC, created_at DESC, evidence_id DESC LIMIT 1",
        &[
            &current.project_id,
            &current.plan_path,
            &current.round_number,
        ],
    )
    .await?
    .map(ReviewEvidence::from_row)
    .transpose()
}

#[derive(Clone, Copy)]
pub enum CaptureBinding<'a> {
    Session(Uuid),
    Stage { task_id: Uuid, stage: &'a str },
}

pub struct Capture<'a> {
    pub project_id: Uuid,
    pub binding: CaptureBinding<'a>,
    pub plan_path: &'a str,
    pub source_plan_path: &'a str,
    pub plan_hash: &'a str,
    pub sections: &'a [SectionHash],
    pub snapshot: &'a [u8],
    pub round_number: i32,
}

pub async fn insert(
    tx: &Transaction<'_>,
    capture: Capture<'_>,
) -> Result<ReviewEvidence, EvidenceError> {
    let id = Uuid::new_v4();
    let (session, task, stage) = match capture.binding {
        CaptureBinding::Session(session) => (Some(session), None, None),
        CaptureBinding::Stage { task_id, stage } => (None, Some(task_id), Some(stage)),
    };
    let sections = serde_json::to_value(capture.sections).map_err(|_| {
        EvidenceError::refusal(
            "invalid_evidence_row",
            "review section manifest could not be encoded",
        )
    })?;
    let row = tx
        .query_one(
            "INSERT INTO plan_review_evidence
         (evidence_id, project_id, plan_path, source_plan_path, plan_hash, section_manifest,
          snapshot, round_number, session_id, task_id, stage, lease_expires_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, NOW() + interval '2 hours')
         RETURNING *",
            &[
                &id,
                &capture.project_id,
                &capture.plan_path,
                &capture.source_plan_path,
                &capture.plan_hash,
                &sections,
                &capture.snapshot,
                &capture.round_number,
                &session,
                &task,
                &stage,
            ],
        )
        .await?;
    ReviewEvidence::from_row(row)
}

pub async fn bind(
    tx: &Transaction<'_>,
    record: &ReviewEvidence,
    writer: Uuid,
    coordinator: Uuid,
    source: &str,
) -> Result<ReviewEvidence, EvidenceError> {
    let row = tx
        .query_one(
            "UPDATE plan_review_evidence
         SET static_writer_session_id = $2, static_coordinator_session_id = $3,
             source_plan_path = COALESCE(source_plan_path, $4), lease_expires_at = NULL
         WHERE evidence_id = $1 RETURNING *",
            &[&record.id, &writer, &coordinator, &source],
        )
        .await?;
    ReviewEvidence::from_row(row)
}

pub async fn expire(
    tx: &Transaction<'_>,
    record: &ReviewEvidence,
) -> Result<ReviewEvidence, EvidenceError> {
    let row = tx
        .query_one(
            "UPDATE plan_review_evidence SET expired_at = COALESCE(expired_at, NOW())
         WHERE evidence_id = $1 RETURNING *",
            &[&record.id],
        )
        .await?;
    ReviewEvidence::from_row(row)
}

pub async fn finalize(
    tx: &Transaction<'_>,
    record: &ReviewEvidence,
    result: &Value,
) -> Result<ReviewEvidence, EvidenceError> {
    let approval = result["verdict"] == "approved";
    let row = tx
        .query_one(
            "UPDATE plan_review_evidence
         SET round_result = $2, finalized_at = NOW(),
             approval_result = CASE WHEN $3 THEN $2 ELSE approval_result END,
             approved_at = CASE WHEN $3 THEN NOW() ELSE approved_at END,
             lesson_mint_status = CASE WHEN $3 THEN 'pending' ELSE lesson_mint_status END
         WHERE evidence_id = $1 RETURNING *",
            &[&record.id, result, &approval],
        )
        .await?;
    ReviewEvidence::from_row(row)
}

pub async fn mint_checkpoint(
    tx: &Transaction<'_>,
    record: &ReviewEvidence,
    status: &str,
    detail: &Value,
) -> Result<ReviewEvidence, EvidenceError> {
    let row = tx
        .query_one(
            "UPDATE plan_review_evidence SET lesson_mint_status = $2, lesson_mint_detail = $3
         WHERE evidence_id = $1 RETURNING *",
            &[&record.id, &status, detail],
        )
        .await?;
    ReviewEvidence::from_row(row)
}
