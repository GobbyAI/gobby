use std::time::SystemTime;

use gobby_core::postgres_pool::Transaction;
use serde_json::json;

use super::{DreamAction, DreamApplyError, PlannedAction};
use crate::write::policy::py_strip;

impl DreamAction {
    pub(super) fn as_str(&self) -> &'static str {
        match self {
            Self::Keep => "keep",
            Self::Review => "review",
            Self::Delete => "delete",
            Self::Refresh { .. } => "refresh",
            Self::Promote => "promote",
        }
    }
}

pub(super) async fn update_memory(
    tx: &Transaction<'_>,
    candidate: &PlannedAction,
    action: &DreamAction,
    stamp: SystemTime,
) -> Result<(), DreamApplyError> {
    let id = candidate.memory_id;
    match action {
        DreamAction::Keep => {
            tx.execute(
                "UPDATE memories SET last_dreamed_at = $2 WHERE id = $1",
                &[&id, &stamp],
            )
            .await?;
        }
        DreamAction::Review | DreamAction::Delete => {
            tx.execute(
                "UPDATE memories SET last_dreamed_at = $2, deleted_at = $2, dream_action = $3
                 WHERE id = $1",
                &[&id, &stamp, &action.as_str()],
            )
            .await?;
        }
        DreamAction::Refresh { content, tags } => {
            let content = py_strip(content);
            let duplicate = tx
                .query_opt(
                    "SELECT 1 FROM memories
                     WHERE content = $1 AND project_id = $2 AND is_global = $3
                       AND id <> $4 AND deleted_at IS NULL LIMIT 1",
                    &[&content, &candidate.project_id, &candidate.is_global, &id],
                )
                .await?;
            if duplicate.is_some() {
                return Err(DreamApplyError::DuplicateContent);
            }
            let tags = tags.as_ref().map(|tags| json!(tags).to_string());
            tx.execute(
                "UPDATE memories SET content = $2, tags = COALESCE($3::text::jsonb, tags),
                     updated_at = now(), last_dreamed_at = $4, vector_needs_reindex = TRUE,
                     graph_processed = FALSE, graph_attempts = 0, graph_status = 'pending'
                 WHERE id = $1",
                &[&id, &content, &tags, &stamp],
            )
            .await?;
        }
        DreamAction::Promote => {
            tx.execute(
                "UPDATE memories SET is_global = TRUE, vector_needs_reindex = TRUE,
                     last_dreamed_at = $2 WHERE id = $1",
                &[&id, &stamp],
            )
            .await?;
        }
    }
    Ok(())
}
