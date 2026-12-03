//! Shared serving binding and projection state for a managed embedding generation.

mod lease;
mod ledger;
mod managed;
mod seam;

use std::collections::BTreeMap;

use serde_json::Value;

pub use lease::EmbeddingServingLease;
pub use ledger::{EmbeddingGenerationState, ProjectionChange, ProjectionChangeKind};
pub use managed::{managed_projection_targets, serving_binding};
pub use seam::{CollectionRebuildSeam, EmbeddingServingSlot, RetargetCapture, ServingGeneration};

use crate::{
    config::EmbeddingConfig,
    postgres_pool::{Pool, TransactionError},
};

/// A projection source and its corresponding Qdrant collection kind.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum ProjectionSourceKind {
    Memory,
    Tool,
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
}

impl EmbeddingGenerationSnapshot {
    /// Read the selected non-secret rows and their global revision in one SQL snapshot.
    pub async fn read(pool: &Pool) -> Result<Self, EmbeddingGenerationError> {
        Self::read_keys(pool, managed::SNAPSHOT_KEYS).await
    }

    async fn read_keys(pool: &Pool, keys: &[&str]) -> Result<Self, EmbeddingGenerationError> {
        pool.transaction(None, async |transaction| {
            let rows = transaction
                .query(
                    "SELECT s.revision, c.key, c.value::text, c.revision
                     FROM config_state AS s
                     LEFT JOIN config_store AS c
                         ON c.key = ANY($1::text[])
                        AND (NOT c.is_secret OR c.key = ANY($2::text[]))
                     WHERE s.id IS TRUE",
                    &[&keys, &managed::LIFECYCLE_KEYS],
                )
                .await?;
            let revision = rows
                .first()
                .ok_or(EmbeddingGenerationError::InvalidSnapshot)?
                .get(0);
            let mut snapshot = Self {
                revision,
                rows: Vec::with_capacity(rows.len()),
            };
            for row in rows {
                if let Some(key) = row.get::<_, Option<String>>(1) {
                    let value: String = row.get(2);
                    snapshot.rows.push(EmbeddingConfigRow {
                        key,
                        value: serde_json::from_str(&value)
                            .map_err(|_| EmbeddingGenerationError::InvalidSnapshot)?,
                        revision: row.get(3),
                    });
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
