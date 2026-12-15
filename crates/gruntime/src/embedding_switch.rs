//! Durable embedding switch journal mutations through the audited config writer.

use gobby_core::{
    config::embedding_keys::{AI_API_BASE, AI_DIM, AI_MODEL, AI_QUERY_PREFIX},
    embedding_generation::{
        CompletedSwitchRecord, EmbeddingGenerationError, EmbeddingGenerationSnapshot,
        SwitchJournal, SwitchPhase,
    },
    postgres_pool::{Pool, Transaction, TransactionError},
};
use serde::Serialize;

use crate::{
    config_write::{self, ConfigWrite, ConfigWriteError},
    json::{self, Json},
    secrets::SecretStore,
    validation::candidate::ConfigPatch,
};

const JOURNAL: &str = "ai.embeddings.switch_run";
const COMPLETED: &str = "ai.embeddings.completed_switch";
const CATALOG: &str = "ai.embeddings.catalog_key";

#[derive(Debug, thiserror::Error)]
pub enum EmbeddingSwitchError {
    #[error("embedding switch journal revision or run changed")]
    SwitchJournalConflict,
    #[error(transparent)]
    Generation(#[from] EmbeddingGenerationError),
    #[error(transparent)]
    Config(#[from] ConfigWriteError),
    #[error(transparent)]
    Storage(#[from] TransactionError),
}

/// The mutation side of an embedding switch. Reads and serving remain in `gobby_core`.
pub struct EmbeddingSwitchJournal<'a> {
    pool: &'a Pool,
    secrets: &'a SecretStore,
}

impl<'a> EmbeddingSwitchJournal<'a> {
    pub fn new(pool: &'a Pool, secrets: &'a SecretStore) -> Self {
        Self { pool, secrets }
    }

    /// Replace or remove a journal when both the configuration revision and owner match.
    pub async fn compare_and_set_switch_journal(
        &self,
        expected_revision: i64,
        expected_run_id: Option<&str>,
        journal: Option<&SwitchJournal>,
    ) -> Result<i64, EmbeddingSwitchError> {
        self.pool
            .transaction(None, async |tx| {
                self.locked_journal(tx, expected_revision, expected_run_id)
                    .await?;
                let mut patch = ConfigPatch {
                    values: Vec::new(),
                    unset: Default::default(),
                    secrets: Vec::new(),
                };
                if let Some(journal) = journal {
                    journal.validate()?;
                    if expected_run_id.is_some_and(|run_id| run_id != journal.run_id) {
                        return Err(EmbeddingSwitchError::SwitchJournalConflict);
                    }
                    patch.values.push((JOURNAL.to_owned(), encode(journal)?));
                } else {
                    patch.unset.insert(JOURNAL.to_owned());
                }
                let committed = match expected_run_id {
                    Some(run_id) => {
                        config_write::commit_switch_in(
                            tx,
                            self.secrets,
                            run_id,
                            &patch,
                            expected_revision,
                        )
                        .await?
                    }
                    None => {
                        let write = ConfigWrite {
                            patch: &patch,
                            expected_revision,
                            source: "embedding_switch",
                            allow_internal: true,
                            namespace: None,
                        };
                        config_write::commit_in(tx, self.secrets, &write).await?
                    }
                };
                Ok(committed.revision)
            })
            .await
    }

    /// Commit structural values, completion proof and the same-run GC obligation in one revision.
    pub async fn complete_embedding_switch(
        &self,
        expected_revision: i64,
        journal: &SwitchJournal,
    ) -> Result<CompletedSwitchRecord, EmbeddingSwitchError> {
        self.pool
            .transaction(None, async |tx| {
                let stored = self
                    .locked_journal(tx, expected_revision, Some(&journal.run_id))
                    .await?;
                if !stored.is_some_and(|stored| stored.phase == SwitchPhase::Flipping) {
                    return Err(EmbeddingSwitchError::SwitchJournalConflict);
                }
                // The audited snapshot bounds the revision. The writer rejects exhaustion.
                let proof = journal.completion_record(expected_revision + 1)?;
                let mut gc = journal.clone();
                gc.phase = SwitchPhase::Gc;
                gc.physical_names.clone_from(&proof.physical_names);
                let patch = ConfigPatch {
                    values: vec![
                        (AI_MODEL.to_owned(), encode(&proof.target_model)?),
                        (AI_DIM.to_owned(), encode(&proof.target_dim)?),
                        (CATALOG.to_owned(), encode(&proof.catalog_key)?),
                        (
                            AI_QUERY_PREFIX.to_owned(),
                            encode(&proof.target_query_prefix)?,
                        ),
                        (AI_API_BASE.to_owned(), encode(&proof.target_api_base)?),
                        (COMPLETED.to_owned(), encode(&proof)?),
                        (JOURNAL.to_owned(), encode(&gc)?),
                    ],
                    unset: Default::default(),
                    secrets: Vec::new(),
                };
                config_write::commit_switch_in(
                    tx,
                    self.secrets,
                    &journal.run_id,
                    &patch,
                    expected_revision,
                )
                .await?;
                Ok(proof)
            })
            .await
    }

    /// Reconstruct a missing or malformed receipt without changing structural values.
    pub async fn repair_completed_switch(
        &self,
        expected_revision: i64,
        journal: &SwitchJournal,
    ) -> Result<(), EmbeddingSwitchError> {
        if !matches!(journal.phase, SwitchPhase::Active | SwitchPhase::Gc) {
            return Err(EmbeddingSwitchError::SwitchJournalConflict);
        }
        let snapshot = EmbeddingGenerationSnapshot::read(self.pool).await?;
        if snapshot.revision != expected_revision
            || snapshot
                .rows
                .iter()
                .find(|row| row.key == COMPLETED)
                .is_some_and(|row| {
                    serde_json::from_value::<CompletedSwitchRecord>(row.value.clone()).is_ok()
                })
        {
            return Err(EmbeddingSwitchError::SwitchJournalConflict);
        }
        let mut completed_journal = journal.clone();
        completed_journal.phase = SwitchPhase::Flipping;
        let mut proof = completed_journal.completion_record(expected_revision)?;
        snapshot.validate_completion_values(&proof)?;
        proof.committed_revision += 1;
        self.pool
            .transaction(None, async |tx| {
                let stored = self
                    .locked_journal(tx, expected_revision, Some(&journal.run_id))
                    .await?;
                if stored.as_ref() != Some(journal) {
                    return Err(EmbeddingSwitchError::SwitchJournalConflict);
                }
                let patch = ConfigPatch {
                    values: vec![(COMPLETED.to_owned(), encode(&proof)?)],
                    unset: Default::default(),
                    secrets: Vec::new(),
                };
                config_write::commit_switch_in(
                    tx,
                    self.secrets,
                    &journal.run_id,
                    &patch,
                    expected_revision,
                )
                .await?;
                Ok(())
            })
            .await
    }

    async fn locked_journal(
        &self,
        tx: &Transaction<'_>,
        expected_revision: i64,
        expected_run_id: Option<&str>,
    ) -> Result<Option<SwitchJournal>, EmbeddingSwitchError> {
        let snapshot = config_write::locked_snapshot(tx, self.secrets).await?;
        if snapshot.revision != expected_revision {
            return Err(EmbeddingSwitchError::SwitchJournalConflict);
        }
        let journal: Option<SwitchJournal> = match snapshot.stored.value(JOURNAL) {
            None | Some(Json::Null) => None,
            Some(value) => Some(
                serde_json::from_str(&json::dumps(value))
                    .map_err(|_| EmbeddingGenerationError::InvalidSwitchJournal)?,
            ),
        };
        if let Some(journal) = &journal {
            journal.validate()?;
        }
        if journal.as_ref().map(|stored| stored.run_id.as_str()) != expected_run_id {
            return Err(EmbeddingSwitchError::SwitchJournalConflict);
        }
        Ok(journal)
    }
}

fn encode(value: &impl Serialize) -> Result<Json, EmbeddingGenerationError> {
    let value =
        serde_json::to_value(value).map_err(|_| EmbeddingGenerationError::InvalidSwitchJournal)?;
    Ok(Json::from(&value))
}
