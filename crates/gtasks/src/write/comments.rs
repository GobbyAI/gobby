//! Task comment writes (src/gobby/servers/routes/tasks_comment_routes.py:74-185).
//!
//! The author-type guards on create are the route's own and stay with the HTTP
//! handler; storage keeps the same-task thread rule and the protected-evidence
//! delete guard, each inside one fenced transaction.

use gobby_core::postgres_pool::{Pool, RowError};
use serde_json::Value;

use super::WriteError;
use crate::detail::{COMMENT_COLUMNS, comment_json};

/// A comment to insert on an already resolved task.
#[derive(Debug, Clone)]
pub struct NewComment<'a> {
    pub task_id: &'a str,
    pub parent_comment_id: Option<&'a str>,
    pub author: &'a str,
    pub author_type: &'a str,
    pub body: &'a str,
}

/// What `delete_comment` did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommentDeletion {
    Deleted,
    /// The comment is protected evidence; the text is Python's 403 detail.
    Protected(&'static str),
    /// No comment with that id on that task.
    Missing,
}

/// Insert `comment` and read the row back in the same transaction.
///
/// A parent that is not a comment on the same task is `WriteError::Invalid` with
/// Python's text. The returned row is committed: the transaction's commit, a
/// deferred constraint's included, has succeeded before this returns.
pub async fn create_comment(pool: &Pool, comment: &NewComment<'_>) -> Result<Value, WriteError> {
    pool.transaction(None, async |tx| {
        if let Some(parent) = comment.parent_comment_id {
            let same_task = tx
                .query_opt(
                    "SELECT 1 FROM task_comments
                     WHERE id = $1::text::uuid AND task_id = $2::text::uuid",
                    &[&parent, &comment.task_id],
                )
                .await?;
            if same_task.is_none() {
                return Err(WriteError::Invalid(
                    "parent_comment_id must reference a comment on the same task".into(),
                ));
            }
        }
        let inserted = tx
            .query_one(
                "INSERT INTO task_comments
                     (id, task_id, parent_comment_id, author, author_type, body)
                 VALUES (gen_random_uuid(), $1::text::uuid, $2::text::uuid, $3, $4, $5)
                 RETURNING id::text",
                &[
                    &comment.task_id,
                    &comment.parent_comment_id,
                    &comment.author,
                    &comment.author_type,
                    &comment.body,
                ],
            )
            .await?;
        let id: String = super::column(&inserted, 0)?;
        let row = tx
            .query_one(
                &format!("SELECT {COMMENT_COLUMNS} FROM task_comments WHERE id = $1::text::uuid"),
                &[&id],
            )
            .await?;
        comment_json(&row).map_err(|error| WriteError::Transaction(RowError::from(error).into()))
    })
    .await
}

/// Delete one comment of `task_id` unless it is protected evidence (close
/// receipts, attestations, task steps, claim flow records, migration snapshots).
pub async fn delete_comment(
    pool: &Pool,
    task_id: &str,
    comment_id: &str,
) -> Result<CommentDeletion, WriteError> {
    pool.transaction(None, async |tx| {
        let deleted = tx
            .execute(
                "DELETE FROM task_comments
                 WHERE id = $1::text::uuid AND task_id = $2::text::uuid
                   AND author_type IS DISTINCT FROM 'close_receipt'
                   AND author_type IS DISTINCT FROM 'task_step'
                   AND author_type IS DISTINCT FROM 'task_attestation'
                   AND author_type IS DISTINCT FROM 'task_claim_flow'
                   AND (author_type IS DISTINCT FROM 'system' OR author NOT LIKE 'migration:%')",
                &[&comment_id, &task_id],
            )
            .await?;
        if deleted > 0 {
            return Ok(CommentDeletion::Deleted);
        }
        let kept = tx
            .query_opt(
                "SELECT author_type FROM task_comments
                 WHERE id = $1::text::uuid AND task_id = $2::text::uuid",
                &[&comment_id, &task_id],
            )
            .await?;
        let Some(kept) = kept else {
            return Ok(CommentDeletion::Missing);
        };
        let author_type: Option<String> = super::column(&kept, 0)?;
        Ok(CommentDeletion::Protected(match author_type.as_deref() {
            Some("close_receipt") => "Close receipts cannot be deleted",
            Some("task_attestation") => "Task attestations cannot be deleted",
            Some("task_step") => "Task step records cannot be deleted",
            Some("task_claim_flow") => "Claim flow records cannot be deleted",
            _ => "Migration snapshots cannot be deleted",
        }))
    })
    .await
}
