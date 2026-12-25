use std::time::SystemTime;

use gobby_core::embedding_generation::EmbeddingGenerationState;
use gobby_core::family::{ConfigEpoch, FamilyContext};
use gobby_core::postgres_pool::Transaction;
use uuid::Uuid;

use super::{DreamApplyError, DreamStore};
use crate::store::MemoryStore;
use crate::write::projection::purge_deleted_batch;
use crate::write::store::{Scope, append, lock_memories};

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
        let removed = self
            .purge_hidden(action, older_than_days, now, false)
            .await?;
        Ok(removed.into_iter().map(|(id, _)| id).collect())
    }

    /// Require native write authority, then clean up projections for the committed IDs.
    pub async fn purge_dream_hidden_with_projections(
        &self,
        action: DreamHiddenAction,
        older_than_days: i32,
        now: SystemTime,
        family: FamilyContext,
        epoch: ConfigEpoch,
    ) -> Result<u64, DreamApplyError> {
        let removed = self
            .purge_hidden(action, older_than_days, now, true)
            .await?;
        let count = removed.len() as u64;
        if count != 0 {
            let store = MemoryStore::new(self.pool.clone(), family);
            purge_deleted_batch(&store, epoch, removed).await;
        }
        Ok(count)
    }

    async fn purge_hidden(
        &self,
        action: DreamHiddenAction,
        older_than_days: i32,
        now: SystemTime,
        require_fence: bool,
    ) -> Result<Vec<(Uuid, Scope)>, DreamApplyError> {
        if older_than_days <= 0 {
            return Err(DreamApplyError::InvalidRetention);
        }
        let action = match action {
            DreamHiddenAction::Delete => "delete",
            DreamHiddenAction::Review => "review",
        };
        let projections = EmbeddingGenerationState::new(self.pool.clone());
        let purge = async |tx: &Transaction<'_>| {
            lock_memories(tx, std::iter::empty()).await?;
            let rows = tx
                .query(
                    "DELETE FROM memories WHERE dream_action = $1 AND deleted_at IS NOT NULL
                       AND deleted_at < $3::timestamptz
                           - ($2::integer::double precision * INTERVAL '1 day')
                     RETURNING id, COALESCE(project_id::text, ''), is_global",
                    &[&action, &older_than_days, &now],
                )
                .await?;
            let mut removed: Vec<(Uuid, Scope)> = rows
                .iter()
                .map(|row| {
                    (
                        row.get(0),
                        Scope {
                            project_id: row.get(1),
                            is_global: row.get(2),
                        },
                    )
                })
                .collect();
            removed.sort_unstable_by_key(|(id, _)| *id);
            for (id, _) in &removed {
                append(tx, &projections, *id, true).await?;
            }
            Ok(removed)
        };
        if require_fence {
            self.pool.fenced_transaction(None, purge).await
        } else {
            self.pool.transaction(None, purge).await
        }
    }
}
