//! Shared serving binding and projection state for a managed embedding generation.

use std::collections::BTreeMap;

use serde_json::Value;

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

/// One non-secret configuration override as read from the hub.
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
    pub async fn read(_pool: &Pool) -> Result<Self, EmbeddingGenerationError> {
        Err(EmbeddingGenerationError::Unavailable)
    }
}

/// Effective embedding configuration already resolved by the serving caller.
pub struct CapturedEmbeddingConfig {
    pub config: EmbeddingConfig,
    pub dim: u32,
    pub revision: i64,
}

/// The model and collection state a consumer serves together.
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
        _kind: ProjectionSourceKind,
        _primary: &'a str,
    ) -> Result<&'a str, EmbeddingGenerationError> {
        Err(EmbeddingGenerationError::Unavailable)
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
    #[error("embedding generation is unavailable")]
    Unavailable,
    #[error(transparent)]
    Storage(#[from] TransactionError),
}

pub fn managed_projection_targets(
    _snapshot: &EmbeddingGenerationSnapshot,
    _kind: ProjectionSourceKind,
    primary: &str,
) -> Result<Vec<String>, EmbeddingGenerationError> {
    Ok(vec![primary.to_owned()])
}

pub fn serving_binding(
    _snapshot: &EmbeddingGenerationSnapshot,
    _captured: CapturedEmbeddingConfig,
    _unmanaged_watermark: i64,
) -> Result<EmbeddingServingBinding, EmbeddingGenerationError> {
    Err(EmbeddingGenerationError::Unavailable)
}
