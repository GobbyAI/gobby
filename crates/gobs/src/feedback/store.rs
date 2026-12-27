use chrono::{DateTime, Utc};
use gobby_core::postgres_pool::{Pool, Transaction};
use serde_json::{Value, json};
use tokio_postgres::Row;
use uuid::Uuid;

use super::FeedbackError;

pub(super) struct Run {
    pub id: Uuid,
    pub status: String,
    pub dry_run: bool,
    pub created_at: DateTime<Utc>,
    pub observations: Vec<Value>,
    pub findings: Option<Value>,
    pub actions: Value,
    pub digest: Option<String>,
}

impl Run {
    fn from_row(row: &Row) -> Result<Self, FeedbackError> {
        Ok(Self {
            id: row.try_get("id")?,
            status: row.try_get("status")?,
            dry_run: row.try_get("dry_run")?,
            created_at: row.try_get("created_at")?,
            observations: serde_json::from_value(row.try_get("observations")?)?,
            findings: row.try_get("findings")?,
            actions: row
                .try_get::<_, Option<Value>>("actions")?
                .unwrap_or_else(|| json!({})),
            digest: row.try_get("digest_md")?,
        })
    }

    pub fn require_running(&self) -> Result<(), FeedbackError> {
        if self.status == "running" {
            Ok(())
        } else {
            Err(FeedbackError::Invalid(
                "Feedback review is no longer accepting submissions".into(),
            ))
        }
    }
}

pub(super) enum Batch {
    Empty,
    Existing(Value),
    Frozen(Run),
}

pub(super) async fn admission_lock(tx: &Transaction<'_>) -> Result<(), FeedbackError> {
    tx.query_one(
        "SELECT pg_advisory_xact_lock(hashtextextended('feedback-review', 0))",
        &[],
    )
    .await?;
    Ok(())
}

pub(super) async fn freeze(
    pool: &Pool,
    id: Uuid,
    dry_run: bool,
    started_at: DateTime<Utc>,
    limit: i64,
) -> Result<Batch, FeedbackError> {
    pool.fenced_transaction(None, async |tx| {
        admission_lock(tx).await?;
        if let Some(row) = tx
            .query_opt("SELECT * FROM feedback_review_runs WHERE id = $1", &[&id])
            .await?
        {
            let actions = row
                .try_get::<_, Option<Value>>("actions")?
                .unwrap_or_else(|| json!({}));
            return Ok(Batch::Existing(outcome(
                id,
                row.try_get("status")?,
                row.try_get("dry_run")?,
                row.try_get("rows_considered")?,
                &actions,
            )));
        }
        if tx
            .query_opt(
                "SELECT 1 FROM feedback_review_runs WHERE status = 'running' LIMIT 1",
                &[],
            )
            .await?
            .is_some()
        {
            return Ok(Batch::Empty);
        }
        let rows = tx
            .query(
                "SELECT created_at, to_jsonb(f) - 'reviewed' - 'review_run_id'
               FROM session_feedback f WHERE NOT reviewed ORDER BY created_at, id LIMIT $1",
                &[&limit],
            )
            .await?;
        let (Some(first), Some(last)) = (rows.first(), rows.last()) else {
            return Ok(Batch::Empty);
        };
        let start: DateTime<Utc> = first.try_get(0)?;
        let end: DateTime<Utc> = last.try_get(0)?;
        let observations = rows
            .iter()
            .map(|row| row.try_get(1))
            .collect::<Result<Vec<Value>, _>>()?;
        let count = i32::try_from(observations.len())
            .map_err(|_| FeedbackError::Invalid("feedback batch exceeds storage limit".into()))?;
        let snapshot = json!(observations);
        tx.execute(
            "INSERT INTO feedback_review_runs (id, status, dry_run, window_start, window_end,
                                               rows_considered, created_at, observations)
             VALUES ($1, 'running', $2, $3, $4, $5, $6, $7)",
            &[&id, &dry_run, &start, &end, &count, &started_at, &snapshot],
        )
        .await?;
        Ok(Batch::Frozen(Run {
            id,
            status: "running".into(),
            dry_run,
            created_at: started_at,
            observations,
            findings: None,
            actions: json!({}),
            digest: None,
        }))
    })
    .await
}

pub(super) fn outcome(id: Uuid, status: &str, dry: bool, count: i32, actions: &Value) -> Value {
    json!({
        "status": status,
        "run_id": id,
        "dry_run": dry,
        "rows_considered": count,
        "tasks_filed": actions["filed"].as_array().map_or(0, Vec::len),
        "deduplicated": actions["deduplicated"].as_u64().unwrap_or(0),
        "reviewer_agent_run_id": actions["reviewer_agent_run_id"],
        "report_path": actions["report_path"],
    })
}

pub(super) async fn locked_run(tx: &Transaction<'_>, id: Uuid) -> Result<Run, FeedbackError> {
    let row = tx
        .query_opt(
            "SELECT * FROM feedback_review_runs WHERE id = $1 FOR UPDATE",
            &[&id],
        )
        .await?
        .ok_or_else(|| FeedbackError::Invalid(format!("Unknown feedback review run: {id}")))?;
    Run::from_row(&row)
}

pub(super) async fn current_run(pool: &Pool, id: Uuid) -> Result<Run, FeedbackError> {
    let client = pool.get().await?;
    let row = client
        .query_opt("SELECT * FROM feedback_review_runs WHERE id = $1", &[&id])
        .await?
        .ok_or_else(|| FeedbackError::Invalid(format!("Unknown feedback review run: {id}")))?;
    Run::from_row(&row)
}

pub(super) async fn attempts(
    pool: &Pool,
    id: Uuid,
    attempts: &[Value],
) -> Result<(), FeedbackError> {
    let attempts = json!({"review_attempts": attempts});
    pool.fenced_transaction(None, async |tx| {
        let run = locked_run(tx, id).await?;
        run.require_running()?;
        tx.execute(
            "UPDATE feedback_review_runs SET actions = COALESCE(actions, '{}'::jsonb) || $2
              WHERE id = $1",
            &[&id, &attempts],
        )
        .await?;
        Ok(())
    })
    .await
}

pub(super) async fn checkpoint(
    pool: &Pool,
    id: Uuid,
    findings: &Value,
    actions: &Value,
) -> Result<(), FeedbackError> {
    pool.fenced_transaction(None, async |tx| {
        locked_run(tx, id).await?.require_running()?;
        tx.execute(
            "UPDATE feedback_review_runs SET findings = $2, actions = $3 WHERE id = $1",
            &[&id, &findings, &actions],
        )
        .await?;
        Ok(())
    })
    .await
}

pub(super) async fn fail_run(pool: &Pool, id: Uuid, error: &str) -> Result<(), FeedbackError> {
    pool.fenced_transaction(None, async |tx| {
        tx.execute(
            "UPDATE feedback_review_runs SET status = 'failed', error = $2, completed_at = now(),
                    actions = COALESCE(actions, '{}'::jsonb) || jsonb_build_object(
                        'reviewer_agent_run_id', COALESCE(actions->'reviewer_agent_run_id',
                            actions->'review_attempts'->-1->'agent_run_id'),
                        'review_attempts', COALESCE(actions->'review_attempts', '[]'::jsonb))
              WHERE id = $1 AND status = 'running'",
            &[&id, &error],
        )
        .await?;
        Ok(())
    })
    .await
}

pub(super) async fn interrupt_cancelled_run(pool: &Pool, id: Uuid) -> Result<(), FeedbackError> {
    pool.fenced_transaction(None, async |tx| {
        let mut run = locked_run(tx, id).await?;
        if run.status == "running" {
            let now = Utc::now();
            if let Some(attempt) = run.actions["review_attempts"]
                .as_array_mut()
                .and_then(|attempts| attempts.last_mut())
                && attempt["status"] == "running"
            {
                attempt["status"] = json!("interrupted");
                attempt["completed_at"] = json!(now.to_rfc3339());
                attempt["error"] = json!("CancelledError");
            }
            tx.execute(
                "UPDATE feedback_review_runs SET status = 'interrupted', completed_at = $2,
                    error = 'CancelledError', actions = $3 WHERE id = $1",
                &[&id, &now, &run.actions],
            )
            .await?;
        }
        Ok(())
    })
    .await
}

pub(super) async fn complete(
    tx: &Transaction<'_>,
    run: &Run,
    findings: &Value,
    actions: &mut Value,
    digest: &str,
) -> Result<&'static str, FeedbackError> {
    let failed: Vec<&str> = actions["failed"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|failure| {
            failure["observation_ids"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
        })
        .collect();
    let status = if failed.is_empty() {
        "completed"
    } else {
        "partial"
    };
    let error = (!failed.is_empty())
        .then_some("Some task actions failed; their observations remain unreviewed");
    if !run.dry_run {
        let ids = run
            .observations
            .iter()
            .filter_map(|row| row["id"].as_str())
            .filter(|id| !failed.contains(id))
            .map(Uuid::parse_str)
            .collect::<Result<Vec<_>, _>>()?;
        let consumed = tx
            .execute(
                "UPDATE session_feedback SET reviewed = true, review_run_id = $1
              WHERE id = ANY($2) AND NOT reviewed",
                &[&run.id, &ids],
            )
            .await?;
        actions["rows_marked_reviewed"] = json!(consumed);
    }
    tx.execute(
        "UPDATE feedback_review_runs SET status = $2, findings = $3, actions = $4,
                 digest_md = $5, error = $6, completed_at = now() WHERE id = $1",
        &[&run.id, &status, &findings, &*actions, &digest, &error],
    )
    .await?;
    Ok(status)
}

pub(super) async fn report_history(
    tx: &Transaction<'_>,
    run: &Run,
    path: &str,
) -> Result<Vec<Run>, FeedbackError> {
    tx.query(
        "SELECT * FROM feedback_review_runs
          WHERE actions->>'report_path' = $1 AND id <> $2 AND dry_run = $3
            AND findings IS NOT NULL ORDER BY created_at, id",
        &[&path, &run.id, &run.dry_run],
    )
    .await?
    .iter()
    .map(Run::from_row)
    .collect()
}
