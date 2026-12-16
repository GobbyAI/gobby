//! Guarded correction of a closed task's originally reviewed commit marker.
//!
//! Python's contract: the MCP tool (`mcp_proxy/tools/tasks/_lifecycle_candidate_repair.py`)
//! and `repair_closed_candidate` with `_original_close_reason`
//! (`storage/tasks/_lifecycle.py:40-181`). Every check keeps Python's order and words. The
//! marker update and its lifecycle audit commit in one transaction.

use std::collections::BTreeSet;
use std::path::Path;

use chrono::{DateTime, FixedOffset, Utc};
use gobby_core::daemon_git::DaemonGit;
use gobby_core::postgres_pool::{Pool, RowError, Transaction, TransactionError};
use serde_json::{Value, json};
use uuid::Uuid;

use super::envelope_git::Git;
use crate::detail::resolve_mcp_task_reference;
use crate::git::{CheckoutScope, resolve_task_repo_path};

const REQUIRED: &str = "A task, original close review and active caller are required.";
const MACHINE: &str = "Repair requires a registered caller with a machine identity.";
const CANDIDATE: &str = "The original explicit candidate and registered checkout are required.";
const UNRESOLVED: &str = "Git cannot resolve the originally reviewed commit object.";
const SHAPE: &str = "Repair requires an audit reason and a full reviewed candidate SHA.";
const FOREIGN_REVIEW: &str = "The original close review must belong to this task.";
const FOREIGN_CALLER: &str = "Repair requires a registered caller in the task project.";
const NOT_CLOSED: &str = "Repair requires an unclaimed CLOSED/VALID task outside integration.";
const MARKER: &str = "The closed marker changed; inspect canonical state before retrying.";
const UNPROVEN: &str = "The review does not prove this original closed state.";
const EVIDENCE: &str = "The review's original request and VALID evidence are required.";
const NOT_EXACT: &str =
    "Only the exact explicit candidate of a completed VALID review can be repaired.";
const LINKS: &str = "The complete linked commit set must still match the original review.";

/// The tool's arguments, as the caller supplied them.
pub struct RepairRequest<'a> {
    pub task_id: &'a str,
    pub review_id: &'a str,
    pub expected_closed_commit_sha: &'a str,
    pub reason: &'a str,
    pub project_path: Option<&'a str>,
    pub preview: bool,
}

/// Why a repair changed nothing.
#[derive(Debug)]
pub enum RepairRefusal {
    /// Python's `ValueError` text, answered as `closed_candidate_repair_refused`.
    Refused(String),
    Database(TransactionError),
}

impl From<TransactionError> for RepairRefusal {
    fn from(error: TransactionError) -> Self {
        Self::Database(error)
    }
}

impl From<tokio_postgres::Error> for RepairRefusal {
    fn from(error: tokio_postgres::Error) -> Self {
        Self::Database(error.into())
    }
}

fn refused<T>(text: impl Into<String>) -> Result<T, RepairRefusal> {
    Err(RepairRefusal::Refused(text.into()))
}

fn column(error: tokio_postgres::Error) -> RepairRefusal {
    RepairRefusal::Database(RowError::from(error).into())
}

/// Correct `request`'s task marker to the full candidate its original close review named.
/// `caller` is the verified calling session and `local_machine` this daemon's machine; only a
/// caller registered on this machine reaches the checkout. Preview writes nothing.
pub async fn repair_closed_candidate(
    pool: &Pool,
    local_machine: &str,
    caller: &str,
    request: &RepairRequest<'_>,
) -> Result<Value, RepairRefusal> {
    let client = pool.get().await.map_err(TransactionError::from)?;
    let session = match Uuid::parse_str(caller) {
        Ok(id) => {
            client
                .query_opt(
                    "SELECT id::text, project_id::text, machine_id::text FROM sessions
                     WHERE id = $1",
                    &[&id],
                )
                .await?
        }
        Err(_) => None,
    };
    let caller_project: Option<String> = match &session {
        Some(row) => row.try_get(1).map_err(column)?,
        None => None,
    };
    let task_id =
        match resolve_mcp_task_reference(&client, request.task_id, caller_project.as_deref())
            .await?
        {
            Ok(id) => id,
            Err(text) => return refused(text),
        };
    let close_arguments: Option<Value> = match Uuid::parse_str(request.review_id) {
        Ok(id) => client
            .query_opt(
                "SELECT close_arguments FROM task_close_review_history WHERE id = $1",
                &[&id],
            )
            .await?
            .map(|row| row.try_get(0))
            .transpose()
            .map_err(column)?,
        Err(_) => None,
    };
    let (Some(session), Some(close_arguments)) = (session, close_arguments) else {
        return refused(REQUIRED);
    };
    let by_session: String = session.try_get(0).map_err(column)?;
    let Some(caller_machine) = session.try_get::<_, Option<String>>(2).map_err(column)? else {
        return refused(MACHINE);
    };
    let checkout = CheckoutScope {
        task_id: &task_id,
        project_id: caller_project.as_deref().unwrap_or_default(),
        current_machine: local_machine,
        caller_machine: Some(&caller_machine),
        project_path: request.project_path,
    };
    let root = match resolve_task_repo_path(&client, &checkout).await? {
        Ok(root) => root,
        Err(refusal) => return refused(refusal.to_string()),
    };
    drop(client);
    let Some(requested) = close_arguments["commit_sha"].as_str() else {
        return refused(CANDIDATE);
    };
    let Some(candidate) = resolve_commit(&root, requested).await else {
        return refused(UNRESOLVED);
    };
    let reason = request.reason.trim();
    if reason.chars().count() < 20 || !is_full_sha(&candidate) {
        return refused(SHAPE);
    }
    let marker = Marker {
        task_id: &task_id,
        review_id: request.review_id,
        candidate: &candidate,
        expected: request.expected_closed_commit_sha,
        by_session: &by_session,
        reason,
        preview: request.preview,
    };
    pool.transaction(None, async |tx| marker.apply(tx).await)
        .await
}

/// `resolve_commit`: the commit object Git resolves the reviewed revision to.
async fn resolve_commit(root: &Path, revision: &str) -> Option<String> {
    let backend = DaemonGit::new();
    let git = Git {
        backend: &backend,
        root,
    };
    git.text(&[
        "rev-parse",
        "--verify",
        "--end-of-options",
        &format!("{revision}^{{commit}}"),
    ])
    .await
    .map(|sha| sha.trim().to_owned())
}

/// `re.fullmatch(r"[0-9a-f]{40}", ...)`.
fn is_full_sha(value: &str) -> bool {
    value.len() == 40
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// The validated inputs of the storage step.
struct Marker<'a> {
    task_id: &'a str,
    review_id: &'a str,
    candidate: &'a str,
    expected: &'a str,
    by_session: &'a str,
    reason: &'a str,
    preview: bool,
}

impl Marker<'_> {
    /// The storage step, under the task row lock: prove the original closed state, then write
    /// the marker and its audit together.
    async fn apply(&self, tx: &Transaction<'_>) -> Result<Value, RepairRefusal> {
        let task_id = Uuid::parse_str(self.task_id).map_err(|_| refusal(FOREIGN_REVIEW))?;
        let task = tx
            .query_opt(
                "SELECT project_id::text, closed_at, review_status, claimed_by_session_id,
                        is_escalated, merge_in_progress, closed_commit_sha,
                        closed_in_session_id::text, closed_reason, commits
                 FROM tasks WHERE id = $1 FOR UPDATE",
                &[&task_id],
            )
            .await?;
        let review = match Uuid::parse_str(self.review_id) {
            Ok(id) => {
                tx.query_opt(
                    "SELECT task_id, status, error, completed_at, created_at,
                            caller_session_id::text, close_arguments, result_payload,
                            stable_facts
                     FROM task_close_review_history WHERE id = $1",
                    &[&id],
                )
                .await?
            }
            Err(_) => None,
        };
        let (Some(task), Some(review)) = (task, review) else {
            return refused(FOREIGN_REVIEW);
        };
        if review.try_get::<_, Uuid>(0).map_err(column)? != task_id {
            return refused(FOREIGN_REVIEW);
        }
        let project: String = task.try_get(0).map_err(column)?;
        let actor = match Uuid::parse_str(self.by_session) {
            Ok(id) => {
                tx.query_opt(
                    "SELECT project_id::text FROM sessions WHERE id = $1",
                    &[&id],
                )
                .await?
            }
            Err(_) => None,
        };
        let actor_project: Option<String> = match actor {
            Some(row) => row.try_get(0).map_err(column)?,
            None => return refused(FOREIGN_CALLER),
        };
        if actor_project.as_deref() != Some(project.as_str()) {
            return refused(FOREIGN_CALLER);
        }
        let closed_at: Option<DateTime<Utc>> = task.try_get(1).map_err(column)?;
        let valid = task.try_get::<_, String>(2).map_err(column)? == "valid";
        let claimed = task
            .try_get::<_, Option<Uuid>>(3)
            .map_err(column)?
            .is_some();
        let escalated: bool = task.try_get(4).map_err(column)?;
        let merging: bool = task.try_get(5).map_err(column)?;
        let Some(closed_at) = closed_at.filter(|_| valid && !claimed && !escalated && !merging)
        else {
            return refused(NOT_CLOSED);
        };
        let closed_commit: Option<String> = task.try_get(6).map_err(column)?;
        if closed_commit.as_deref() != Some(self.expected) {
            return refused(MARKER);
        }
        let completed: Option<DateTime<Utc>> = review.try_get(3).map_err(column)?;
        let created: DateTime<Utc> = review.try_get(4).map_err(column)?;
        let closer: Option<String> = task.try_get(7).map_err(column)?;
        let reviewer: String = review.try_get(5).map_err(column)?;
        let proven = review.try_get::<_, String>(1).map_err(column)? == "closed"
            && review
                .try_get::<_, Option<String>>(2)
                .map_err(column)?
                .is_none()
            && completed.is_some_and(|completed| created <= closed_at && closed_at <= completed)
            && closer.as_deref() == Some(reviewer.as_str());
        if !proven {
            return refused(UNPROVEN);
        }
        let arguments: Value = review.try_get(6).map_err(column)?;
        let payload: Option<Value> = review.try_get(7).map_err(column)?;
        let facts: Option<Value> = review.try_get(8).map_err(column)?;
        let (Some(arguments), Some(payload), Some(facts)) = (
            arguments.as_object(),
            payload.as_ref().and_then(Value::as_object),
            facts.as_ref().and_then(Value::as_object),
        ) else {
            return refused(EVIDENCE);
        };
        let closed_reason: Option<String> = task.try_get(8).map_err(column)?;
        let original =
            original_close_reason(tx, task_id, closed_at, closed_reason.as_deref()).await?;
        let exact = payload.get("closed") == Some(&json!(true))
            && payload.get("validation_status") == Some(&json!("valid"))
            && payload.get("status") == Some(&json!("closed"))
            && payload.get("event") == Some(&json!("task_close_review_completed"))
            && payload.get("review_id") == Some(&json!(self.review_id))
            && payload.get("task_id") == Some(&json!(self.task_id))
            && arguments.get("commit_sha") == Some(&json!(self.candidate))
            && arguments.get("reason").unwrap_or(&Value::Null)
                == &original.map_or(Value::Null, Value::from);
        if !exact {
            return refused(NOT_EXACT);
        }
        let links = match task.try_get::<_, Option<Value>>(9).map_err(column)? {
            Some(Value::Null) | None => Value::Array(Vec::new()),
            Some(links) => links,
        };
        let Some(linked) = strings(&links) else {
            return refused(LINKS);
        };
        let Some(reviewed) = facts.get("commit_shas").and_then(strings) else {
            return refused(LINKS);
        };
        let same_set = linked.iter().collect::<BTreeSet<_>>() == reviewed.iter().collect();
        if !same_set
            || !linked
                .iter()
                .any(|sha| self.candidate.starts_with(sha.as_str()))
        {
            return refused(LINKS);
        }
        let mut result = json!({
            "success": true,
            "preview": self.preview,
            "task_id": self.task_id,
            "review_id": self.review_id,
            "previous_closed_commit_sha": self.expected,
            "candidate_commit_sha": self.candidate,
            "closed": true,
            "review_status": "valid",
            "applied": false,
            "commit_shas": links,
        });
        if self.preview {
            return Ok(result);
        }
        tx.execute(
            "UPDATE tasks SET closed_commit_sha = $1, updated_at = $2 WHERE id = $3",
            &[&self.candidate, &Utc::now(), &task_id],
        )
        .await?;
        // One transaction: an audit failure rolls back the marker correction.
        let audit = format!(
            "repair_closed_candidate: review={}; {} -> {}; {}",
            self.review_id, self.expected, self.candidate, self.reason
        );
        tx.execute(
            "INSERT INTO task_lifecycle_events (task_id, from_state, to_state, reason, by_actor)
             VALUES ($1, 'closed', 'closed', $2, $3)",
            &[&task_id, &audit, &self.by_session],
        )
        .await?;
        result["applied"] = json!(true);
        Ok(result)
    }
}

fn refusal(text: &str) -> RepairRefusal {
    RepairRefusal::Refused(text.to_owned())
}

/// A JSON list of strings, else `None`.
fn strings(value: &Value) -> Option<Vec<String>> {
    value
        .as_array()?
        .iter()
        .map(|item| item.as_str().map(str::to_owned))
        .collect()
}

/// `_original_close_reason`: the exact reason archived when migration 477 normalized a
/// closure, else the stored one.
async fn original_close_reason(
    tx: &Transaction<'_>,
    task_id: Uuid,
    closed_at: DateTime<Utc>,
    closed_reason: Option<&str>,
) -> Result<Option<String>, RepairRefusal> {
    let rows = tx
        .query(
            "SELECT body FROM task_comments
             WHERE task_id = $1 AND author = 'migration:477' AND author_type = 'system'",
            &[&task_id],
        )
        .await?;
    for row in rows {
        let body: String = row.try_get(0).map_err(column)?;
        if let Some(original) = archived_reason(&body, closed_at, closed_reason) {
            return Ok(original);
        }
    }
    Ok(closed_reason.map(str::to_owned))
}

/// One snapshot's original reason when it archives this closure, as `Some(original)`.
fn archived_reason(
    body: &str,
    closed_at: DateTime<Utc>,
    closed_reason: Option<&str>,
) -> Option<Option<String>> {
    let snapshot: Value = serde_json::from_str(body).ok()?;
    if snapshot.get("kind")? != "legacy_close_reason_snapshot"
        || iso_instant(snapshot.get("closed_at")?.as_str()?)? != closed_at
    {
        return None;
    }
    let original = match snapshot.get("closed_reason") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => Some(text.as_str()),
        Some(_) => return None,
    };
    let normalized = match original.unwrap_or_default() {
        "obsolete" => "moot",
        "duplicate" => "superseded",
        "wont_fix" | "out_of_repo" => "wont_do",
        _ => "done",
    };
    (Some(normalized) == closed_reason).then(|| original.map(str::to_owned))
}

/// `datetime.fromisoformat` for the equality test: only an offset-qualified instant can equal
/// the aware closure time, so a naive or unparsable one matches nothing.
fn iso_instant(text: &str) -> Option<DateTime<FixedOffset>> {
    DateTime::parse_from_rfc3339(text).ok()
}

#[cfg(test)]
#[path = "repair/tests.rs"]
mod tests;
