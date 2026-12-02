use std::sync::Arc;

use super::{
    EmbeddingGenerationError, EmbeddingGenerationSnapshot, ProjectionSourceKind,
    managed::{LIFECYCLE_KEYS, durable_projection_targets},
};
use crate::postgres_pool::{Pool, Transaction};

const LEDGER_LOCK_CLASS: i32 = 0x474F4242;
const LEDGER_LOCK_ID: i32 = 1;

/// Source kind stored in the ledger. Retired entries still advance the replay cursor.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProjectionChangeKind {
    Managed(ProjectionSourceKind),
    RetiredGithubIssue,
}

impl ProjectionChangeKind {
    fn from_ledger(kind: &str) -> Result<Self, EmbeddingGenerationError> {
        match kind {
            "github_issue" => Ok(Self::RetiredGithubIssue),
            _ => kind.parse().map(Self::Managed),
        }
    }
}

/// A source mutation in projection replay order.
#[derive(Debug, Eq, PartialEq)]
pub struct ProjectionChange {
    pub sequence: i64,
    pub source_kind: ProjectionChangeKind,
    pub source_id: String,
    pub is_tombstone: bool,
}

impl ProjectionSourceKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Memory => "memory",
            Self::Tool => "tool",
        }
    }
}

impl std::str::FromStr for ProjectionSourceKind {
    type Err = EmbeddingGenerationError;

    fn from_str(kind: &str) -> Result<Self, Self::Err> {
        match kind {
            "memory" => Ok(Self::Memory),
            "tool" => Ok(Self::Tool),
            _ => Err(EmbeddingGenerationError::UnsupportedSourceKind),
        }
    }
}

/// Durable ledger, serving acknowledgements and projection targets on the hub.
#[derive(Clone)]
pub struct EmbeddingGenerationState {
    pub(super) pool: Arc<Pool>,
}

impl EmbeddingGenerationState {
    pub fn new(pool: Arc<Pool>) -> Self {
        Self { pool }
    }

    /// Append after the caller has acquired its project and source write fences.
    pub async fn append_change(
        &self,
        transaction: &Transaction<'_>,
        kind: ProjectionSourceKind,
        source_id: &str,
        is_tombstone: bool,
    ) -> Result<i64, EmbeddingGenerationError> {
        if source_id.is_empty() {
            return Err(EmbeddingGenerationError::MissingSourceId);
        }
        transaction
            .query_one(
                "SELECT pg_advisory_xact_lock_shared($1::int4, $2::int4)",
                &[&LEDGER_LOCK_CLASS, &LEDGER_LOCK_ID],
            )
            .await?;
        let row = transaction
            .query_one(
                "INSERT INTO embedding_projection_changes (source_kind, source_id, is_tombstone)
                 VALUES ($1, $2, $3) RETURNING sequence",
                &[&kind.as_str(), &source_id, &is_tombstone],
            )
            .await?;
        Ok(row.get(0))
    }

    /// Return a bound every later-committed change strictly exceeds.
    pub async fn watermark(&self) -> Result<i64, EmbeddingGenerationError> {
        if Pool::in_transaction_callback() {
            return Err(EmbeddingGenerationError::AmbientTransaction);
        }
        self.pool
            .transaction(None, async |transaction| {
                transaction
                    .query_one(
                        "SELECT pg_advisory_xact_lock($1::int4, $2::int4)",
                        &[&LEDGER_LOCK_CLASS, &LEDGER_LOCK_ID],
                    )
                    .await?;
                let row = transaction
                    .query_one(
                        "SELECT COALESCE(MAX(sequence), 0) FROM embedding_projection_changes",
                        &[],
                    )
                    .await?;
                Ok(row.get(0))
            })
            .await
    }

    /// Read changes after the supplied sequence, optionally through an inclusive end.
    pub async fn changes_after(
        &self,
        sequence: i64,
        up_to: Option<i64>,
    ) -> Result<Vec<ProjectionChange>, EmbeddingGenerationError> {
        self.pool
            .transaction(None, async |transaction| {
                let rows = transaction
                    .query(
                        "SELECT sequence, source_kind, source_id, is_tombstone
                         FROM embedding_projection_changes
                         WHERE sequence > $1 AND ($2::bigint IS NULL OR sequence <= $2)
                         ORDER BY sequence",
                        &[&sequence, &up_to],
                    )
                    .await?;
                rows.into_iter()
                    .map(|row| {
                        Ok(ProjectionChange {
                            sequence: row.get(0),
                            source_kind: ProjectionChangeKind::from_ledger(row.get(1))?,
                            source_id: row.get(2),
                            is_tombstone: row.get(3),
                        })
                    })
                    .collect()
            })
            .await
    }

    /// Read the durable fan-out names for writers without a captured runtime snapshot.
    pub async fn projection_targets(
        &self,
        kind: ProjectionSourceKind,
        primary: &str,
    ) -> Result<Vec<String>, EmbeddingGenerationError> {
        let snapshot = EmbeddingGenerationSnapshot::read_keys(&self.pool, LIFECYCLE_KEYS).await?;
        Ok(durable_projection_targets(&snapshot, kind, primary))
    }
}
