use std::time::SystemTime;

use gobby_core::embedding_generation::EmbeddingGenerationState;
use uuid::Uuid;

use super::{DreamApplyError, DreamStore};
use crate::write::store::{append, lock_memories};

/// The two soft-hidden actions with retention windows.
#[derive(Debug, Clone, Copy)]
pub enum DreamHiddenAction {
    Delete,
    Review,
}

impl DreamStore {
    /// Remove aged rows of one action and commit their projection tombstones together.
    pub async fn purge_dream_hidden(
        &self,
        action: DreamHiddenAction,
        older_than_days: i32,
        now: SystemTime,
    ) -> Result<Vec<Uuid>, DreamApplyError> {
        let action = match action {
            DreamHiddenAction::Delete => "delete",
            DreamHiddenAction::Review => "review",
        };
        let projections = EmbeddingGenerationState::new(self.pool.clone());
        self.pool
            .transaction(None, async |tx| {
                lock_memories(tx, std::iter::empty()).await?;
                let rows = tx
                    .query(
                        "DELETE FROM memories WHERE dream_action = $1 AND deleted_at IS NOT NULL
                           AND deleted_at < $3::timestamptz
                               - ($2::integer::double precision * INTERVAL '1 day')
                         RETURNING id",
                        &[&action, &older_than_days, &now],
                    )
                    .await?;
                let mut ids: Vec<Uuid> = rows.iter().map(|row| row.get(0)).collect();
                ids.sort_unstable();
                for &id in &ids {
                    append(tx, &projections, id, true).await?;
                }
                Ok(ids)
            })
            .await
    }
}
