//! Shared serving binding and projection state for a managed embedding generation.

mod lease;
mod ledger;
mod managed;
mod seam;

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use lease::EmbeddingServingLease;
pub use ledger::{EmbeddingGenerationState, ProjectionChange, ProjectionChangeKind};
pub use managed::{managed_projection_targets, serving_binding};
pub use seam::{CollectionRebuildSeam, EmbeddingServingSlot, RetargetCapture, ServingGeneration};

use crate::{
    config::{CapturedConfigRow, EmbeddingConfig},
    postgres_pool::{Pool, TransactionError},
};

/// A projection source and its corresponding Qdrant collection kind.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum ProjectionSourceKind {
    Memory,
    Tool,
}

/// Phases persisted by the embedding switch journal.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SwitchPhase {
    Staging,
    Building,
    Flipping,
    Active,
    Gc,
    Aborted,
}

/// The durable switch-run row shared with the Python daemon.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SwitchJournal {
    pub run_id: String,
    pub catalog_key: String,
    pub target_dim: u32,
    pub target_model: String,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub target_query_prefix: Option<String>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub target_api_base: Option<String>,
    pub provider: String,
    pub phase: SwitchPhase,
    pub started_at: String,
    pub updated_at: String,
    pub old_catalog_id: Option<String>,
    pub old_dim: Option<u32>,
    #[serde(default)]
    pub old_physical_names: BTreeMap<String, String>,
    #[serde(default)]
    pub physical_names: BTreeMap<String, String>,
    #[serde(default)]
    pub caught_up_watermark: i64,
    pub error: Option<String>,
}

/// Completion proof written with the structural embedding configuration.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct CompletedSwitchRecord {
    pub run_id: String,
    pub committed_revision: i64,
    pub physical_names: BTreeMap<String, String>,
    pub old_physical_names: BTreeMap<String, String>,
    pub caught_up_watermark: i64,
    pub catalog_key: String,
    pub target_dim: u32,
    pub target_model: String,
    pub target_query_prefix: Option<String>,
    pub target_api_base: Option<String>,
}

impl EmbeddingGenerationState {
    /// Replace or remove a switch journal when its revision and run still match.
    pub async fn compare_and_set_switch_journal(
        &self,
        _expected_revision: i64,
        _expected_run_id: Option<&str>,
        _journal: Option<&SwitchJournal>,
    ) -> Result<i64, EmbeddingGenerationError> {
        Err(EmbeddingGenerationError::Unavailable)
    }

    /// Commit the structural values, completion proof, and GC obligation together.
    pub async fn complete_embedding_switch(
        &self,
        _expected_revision: i64,
        _journal: &SwitchJournal,
    ) -> Result<CompletedSwitchRecord, EmbeddingGenerationError> {
        Err(EmbeddingGenerationError::Unavailable)
    }
}

/// The active aliases and staging collection names for the managed kinds.
pub struct CollectionNameResolver {
    pub active_aliases: BTreeMap<ProjectionSourceKind, String>,
    pub physical_names: BTreeMap<ProjectionSourceKind, String>,
}

impl CollectionNameResolver {
    pub fn for_run(_run_id: &str) -> Result<Self, EmbeddingGenerationError> {
        Err(EmbeddingGenerationError::Unavailable)
    }

    pub fn retired_kinds() -> &'static [&'static str] {
        &[]
    }
}

/// One embedding config override or allowlisted lifecycle row from the hub.
pub struct EmbeddingConfigRow {
    pub key: String,
    pub value: Value,
    pub revision: i64,
}

/// The global configuration epoch and its embedding rows.
pub struct EmbeddingGenerationSnapshot {
    pub revision: i64,
    pub rows: Vec<EmbeddingConfigRow>,
    excluded_rows: Vec<CapturedConfigRow>,
}

impl EmbeddingGenerationSnapshot {
    /// Build a snapshot from a complete capture with no excluded rows.
    pub fn from_rows(revision: i64, rows: Vec<EmbeddingConfigRow>) -> Self {
        Self {
            revision,
            rows,
            excluded_rows: Vec::new(),
        }
    }

    /// Capture lifecycle records, visible settings and their global revision in one SQL snapshot.
    pub async fn read(pool: &Pool) -> Result<Self, EmbeddingGenerationError> {
        Self::read_keys(pool, managed::SNAPSHOT_KEYS).await
    }

    async fn read_keys(pool: &Pool, keys: &[&str]) -> Result<Self, EmbeddingGenerationError> {
        pool.transaction(None, async |transaction| {
            let rows = transaction
                .query(
                    "SELECT s.revision, c.key,
                            CASE WHEN NOT c.is_secret OR c.key = ANY($2::text[])
                                 THEN c.value::text END,
                            c.revision
                     FROM config_state AS s
                     LEFT JOIN config_store AS c
                         ON c.key = ANY($1::text[])
                     WHERE s.id IS TRUE",
                    &[&keys, &managed::LIFECYCLE_KEYS],
                )
                .await?;
            let revision = rows
                .first()
                .ok_or(EmbeddingGenerationError::InvalidSnapshot)?
                .get(0);
            let mut snapshot = Self::from_rows(revision, Vec::with_capacity(rows.len()));
            for row in rows {
                if let Some(key) = row.get::<_, Option<String>>(1) {
                    let revision = row.get(3);
                    if let Some(value) = row.get::<_, Option<String>>(2) {
                        snapshot.rows.push(EmbeddingConfigRow {
                            key,
                            value: serde_json::from_str(&value)
                                .map_err(|_| EmbeddingGenerationError::InvalidSnapshot)?,
                            revision,
                        });
                    } else {
                        // Keep the presence and revision, without reading the secret value.
                        snapshot.excluded_rows.push(CapturedConfigRow {
                            key,
                            value: String::new(),
                            is_secret: true,
                            revision,
                        });
                    }
                }
            }
            snapshot.validate()?;
            Ok(snapshot)
        })
        .await
    }
}

/// Effective embedding configuration already resolved by the serving caller.
pub struct CapturedEmbeddingConfig {
    pub config: EmbeddingConfig,
    pub dim: u32,
    pub revision: i64,
}

/// The model and collection state a consumer serves together.
#[derive(Clone, PartialEq)]
pub struct EmbeddingServingBinding {
    pub config: EmbeddingConfig,
    pub dim: u32,
    pub physical_names: Option<BTreeMap<ProjectionSourceKind, String>>,
    pub generation: String,
    pub revision: i64,
    pub caught_up_watermark: i64,
}

impl EmbeddingServingBinding {
    pub fn collection<'a>(
        &'a self,
        kind: ProjectionSourceKind,
        primary: &'a str,
    ) -> Result<&'a str, EmbeddingGenerationError> {
        match &self.physical_names {
            None => Ok(primary),
            Some(names) => names
                .get(&kind)
                .map(String::as_str)
                .filter(|name| !name.is_empty())
                .ok_or(EmbeddingGenerationError::MissingCollection),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum EmbeddingGenerationError {
    #[error("embedding generation snapshot is invalid")]
    InvalidSnapshot,
    #[error("completed embedding generation is invalid")]
    InvalidCompletion,
    #[error("managed embedding generation lacks the requested collection")]
    MissingCollection,
    #[error("projection watermark requires its own transaction")]
    AmbientTransaction,
    #[error("embedding generation has not caught up")]
    NotCaughtUp,
    #[error("embedding serving lease was lost")]
    LeaseLost,
    #[error("embedding serving lease expired")]
    LeaseExpired,
    #[error("embedding serving lease renewal failed transiently")]
    LeaseRenewTransient(#[source] TransactionError),
    #[error("embedding serving retarget is no longer current")]
    StaleRetarget,
    #[error("embedding switch journal revision or run changed")]
    SwitchJournalConflict,
    #[error("embedding serving lease duration is invalid")]
    InvalidLeaseDuration,
    #[error("embedding projection source kind is unsupported")]
    UnsupportedSourceKind,
    #[error("embedding projection source ID is required")]
    MissingSourceId,
    #[error("embedding generation is unavailable")]
    Unavailable,
    #[error(transparent)]
    Storage(#[from] TransactionError),
}
