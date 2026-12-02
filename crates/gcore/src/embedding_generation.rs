//! Shared serving binding and projection state for a managed embedding generation.

mod managed;

use std::collections::BTreeMap;

use serde_json::Value;

pub use managed::{managed_projection_targets, serving_binding};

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
    /// Read the selected non-secret rows and their global revision in one SQL snapshot.
    pub async fn read(pool: &Pool) -> Result<Self, EmbeddingGenerationError> {
        pool.transaction(None, async |transaction| {
            let rows = transaction
                .query(
                    "SELECT s.revision, c.key, c.value::text, c.revision
                     FROM config_state AS s
                     LEFT JOIN config_store AS c
                         ON c.key = ANY($1::text[]) AND NOT c.is_secret
                     WHERE s.id IS TRUE",
                    &[&managed::SNAPSHOT_KEYS],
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
    #[error("embedding generation is unavailable")]
    Unavailable,
    #[error(transparent)]
    Storage(#[from] TransactionError),
}

/// A source mutation in projection replay order.
#[derive(Debug, Eq, PartialEq)]
pub struct ProjectionChange {
    pub sequence: i64,
    pub source_kind: ProjectionSourceKind,
    pub source_id: String,
    pub is_tombstone: bool,
}

pub struct EmbeddingGenerationState;

impl EmbeddingGenerationState {
    pub fn new(_pool: std::sync::Arc<Pool>) -> Self {
        Self
    }

    pub async fn append_change(
        _transaction: &crate::postgres_pool::Transaction<'_>,
        _kind: ProjectionSourceKind,
        _source_id: &str,
        _is_tombstone: bool,
    ) -> Result<i64, EmbeddingGenerationError> {
        Err(EmbeddingGenerationError::Unavailable)
    }

    pub async fn watermark(&self) -> Result<i64, EmbeddingGenerationError> {
        Err(EmbeddingGenerationError::Unavailable)
    }

    pub async fn changes_after(
        &self,
        _sequence: i64,
        _up_to: Option<i64>,
    ) -> Result<Vec<ProjectionChange>, EmbeddingGenerationError> {
        Err(EmbeddingGenerationError::Unavailable)
    }

    pub async fn projection_targets(
        &self,
        _kind: ProjectionSourceKind,
        primary: &str,
    ) -> Result<Vec<String>, EmbeddingGenerationError> {
        Ok(vec![primary.to_owned()])
    }

    pub async fn can_collect(
        &self,
        _generation: &str,
        _revision: i64,
    ) -> Result<bool, EmbeddingGenerationError> {
        Ok(false)
    }

    pub fn prepare_serving_lease(
        &self,
        _daemon_instance_id: uuid::Uuid,
        _binding: &EmbeddingServingBinding,
        _lease_duration: std::time::Duration,
        _required_watermark: i64,
    ) -> EmbeddingServingLease {
        EmbeddingServingLease
    }
}

pub struct EmbeddingServingLease;

impl EmbeddingServingLease {
    pub async fn activate(&self) -> Result<(), EmbeddingGenerationError> {
        Err(EmbeddingGenerationError::Unavailable)
    }

    pub async fn renew(&self) -> Result<(), EmbeddingGenerationError> {
        Err(EmbeddingGenerationError::Unavailable)
    }

    pub fn assert_serving(&self) -> Result<(), EmbeddingGenerationError> {
        Err(EmbeddingGenerationError::Unavailable)
    }

    pub fn fence(&self) {}
}

pub struct RetargetCapture {
    pub rebuild_required: bool,
}

pub struct ServingGeneration {
    pub binding: EmbeddingServingBinding,
    pub lease: std::sync::Arc<EmbeddingServingLease>,
}

/// Holds the published, coherent model, collection and lease.
#[derive(Default)]
pub struct EmbeddingServingSlot;

impl EmbeddingServingSlot {
    pub fn begin_retarget(
        &self,
        _binding: &EmbeddingServingBinding,
    ) -> Result<RetargetCapture, EmbeddingGenerationError> {
        Err(EmbeddingGenerationError::Unavailable)
    }

    pub fn publish_retarget(
        &self,
        _capture: RetargetCapture,
        _binding: EmbeddingServingBinding,
        _lease: std::sync::Arc<EmbeddingServingLease>,
    ) -> Result<(), EmbeddingGenerationError> {
        Err(EmbeddingGenerationError::Unavailable)
    }

    pub fn current(&self) -> Option<std::sync::Arc<ServingGeneration>> {
        None
    }

    pub fn dispose(&self) {}
}

pub trait CollectionRebuildSeam: Send + Sync {
    fn rebuild<'a>(
        &'a self,
        _physical_name: &'a str,
        _config: &'a EmbeddingConfig,
    ) -> std::pin::Pin<Box<dyn Future<Output = Result<(), EmbeddingGenerationError>> + Send + 'a>>
    {
        Box::pin(async { Ok(()) })
    }

    fn project_change<'a>(
        &'a self,
        _source_id: &'a str,
        _physical_name: &'a str,
        _config: &'a EmbeddingConfig,
    ) -> std::pin::Pin<Box<dyn Future<Output = Result<(), EmbeddingGenerationError>> + Send + 'a>>
    {
        Box::pin(async { Ok(()) })
    }

    fn promote<'a>(
        &'a self,
        _config: &'a EmbeddingConfig,
    ) -> std::pin::Pin<Box<dyn Future<Output = Result<(), EmbeddingGenerationError>> + Send + 'a>>
    {
        Box::pin(async { Ok(()) })
    }

    fn discard(
        &self,
    ) -> std::pin::Pin<Box<dyn Future<Output = Result<(), EmbeddingGenerationError>> + Send + '_>>
    {
        Box::pin(async { Ok(()) })
    }
}
