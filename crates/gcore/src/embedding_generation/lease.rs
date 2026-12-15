use std::{
    sync::{Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

use uuid::Uuid;

use super::{EmbeddingGenerationError as Error, EmbeddingGenerationState, EmbeddingServingBinding};
use crate::postgres_pool::{FenceCapture, Transaction, TransactionError};

// Same conservative margin as the Python lease.
const MAX_DEADLINE_MARGIN: Duration = Duration::from_secs(3);
const DEADLINE_MARGIN_DIVISOR: u32 = 10;

enum LeaseStatus {
    Pending,
    Serving(Instant),
    Fenced,
}

/// A single serving acknowledgement and a conservative local deadline.
pub struct EmbeddingServingLease {
    state: EmbeddingGenerationState,
    authority: Option<FenceCapture>,
    daemon_instance_id: Uuid,
    generation: String,
    revision: i64,
    caught_up_watermark: i64,
    required_watermark: i64,
    duration: Duration,
    status: Mutex<LeaseStatus>,
    write: tokio::sync::Mutex<()>,
}

impl EmbeddingGenerationState {
    pub fn prepare_serving_lease(
        &self,
        daemon_instance_id: Uuid,
        binding: &EmbeddingServingBinding,
        lease_duration: Duration,
        required_watermark: i64,
    ) -> EmbeddingServingLease {
        EmbeddingServingLease {
            state: self.clone(),
            authority: None,
            daemon_instance_id,
            generation: binding.generation.clone(),
            revision: binding.revision,
            caught_up_watermark: binding.caught_up_watermark,
            required_watermark,
            duration: lease_duration,
            status: Mutex::new(LeaseStatus::Pending),
            write: tokio::sync::Mutex::new(()),
        }
    }

    /// An expired acknowledgement cannot block retirement of a collection.
    pub async fn can_collect(&self, generation: &str, revision: i64) -> Result<bool, Error> {
        self.pool
            .transaction(None, async |transaction| {
                let row = transaction
                    .query_one(
                        "SELECT NOT EXISTS (
                           SELECT 1 FROM embedding_generation_acks
                           WHERE lease_expires_at > CURRENT_TIMESTAMP
                             AND (acknowledged IS NOT TRUE OR generation <> $1
                                  OR committed_revision <> $2)
                         )",
                        &[&generation, &revision],
                    )
                    .await?;
                Ok(row.get(0))
            })
            .await
    }
}

impl EmbeddingServingLease {
    /// Keeps the daemon's admitted write authority for this acknowledgement's lifetime.
    pub fn with_write_fence(mut self, authority: FenceCapture) -> Result<Self, Error> {
        if !authority.is_armed_for(&self.state.pool) {
            return Err(TransactionError::Unfenced.into());
        }
        self.authority = Some(authority);
        Ok(self)
    }

    /// Record a new acknowledgement only after proving catch-up.
    pub async fn activate(&self) -> Result<(), Error> {
        let _write = self.write.lock().await;
        {
            let mut status = self.local_status();
            if !matches!(*status, LeaseStatus::Pending) {
                return Self::local_deadline(&mut status).map(|_| ());
            }
        }
        if self.required_watermark < 0 || self.caught_up_watermark < self.required_watermark {
            return Err(Error::NotCaughtUp);
        }

        let deadline = self.next_deadline()?;
        let updated = self
            .write_acknowledgement(
                "INSERT INTO embedding_generation_acks (
                             daemon_instance_id, generation, committed_revision, acknowledged,
                             lease_expires_at, updated_at
                         ) VALUES ($1, $2, $3, TRUE,
                                   CURRENT_TIMESTAMP + ($4::float8 * INTERVAL '1 second'),
                                   CURRENT_TIMESTAMP)
                         ON CONFLICT (daemon_instance_id) DO UPDATE SET
                             generation = EXCLUDED.generation,
                             committed_revision = EXCLUDED.committed_revision,
                             acknowledged = EXCLUDED.acknowledged,
                             lease_expires_at = EXCLUDED.lease_expires_at,
                             updated_at = EXCLUDED.updated_at
                         WHERE embedding_generation_acks.committed_revision
                                   < EXCLUDED.committed_revision
                            OR (embedding_generation_acks.committed_revision
                                    = EXCLUDED.committed_revision
                                AND embedding_generation_acks.generation = EXCLUDED.generation)",
            )
            .await?;
        self.finish_write(deadline, updated, false)
    }

    /// Renew a matching, unexpired database acknowledgement.
    pub async fn renew(&self) -> Result<(), Error> {
        let _write = self.write.lock().await;
        self.assert_serving()?;
        let deadline = self.next_deadline()?;
        let updated = self
            .write_acknowledgement(
                "UPDATE embedding_generation_acks
                         SET lease_expires_at =
                                 CURRENT_TIMESTAMP + ($4::float8 * INTERVAL '1 second'),
                             updated_at = CURRENT_TIMESTAMP
                         WHERE daemon_instance_id = $1 AND generation = $2
                           AND committed_revision = $3 AND acknowledged IS TRUE
                           AND lease_expires_at > CURRENT_TIMESTAMP",
            )
            .await;
        match updated {
            Ok(updated) => self.finish_write(deadline, updated, true),
            Err(error @ TransactionError::Stale(_)) if self.authority.is_some() => {
                self.fence();
                Err(error.into())
            }
            Err(error) => {
                self.assert_serving()?;
                Err(Error::LeaseRenewTransient(error))
            }
        }
    }

    async fn write_acknowledgement(&self, sql: &str) -> Result<u64, TransactionError> {
        let pool = &self.state.pool;
        let write = async |transaction: &Transaction<'_>| {
            transaction
                .execute(
                    sql,
                    &[
                        &self.daemon_instance_id,
                        &self.generation,
                        &self.revision,
                        &self.duration.as_secs_f64(),
                    ],
                )
                .await
        };
        match &self.authority {
            Some(authority) => {
                authority
                    .clone()
                    .scope(pool.fenced_transaction(None, write))
                    .await
            }
            None => pool.transaction(None, write).await,
        }
    }

    /// Check the local deadline before any operation using this serving generation.
    pub fn assert_serving(&self) -> Result<(), Error> {
        Self::local_deadline(&mut self.local_status()).map(|_| ())
    }

    pub fn remaining(&self) -> Result<Duration, Error> {
        let deadline = Self::local_deadline(&mut self.local_status())?;
        Ok(deadline.saturating_duration_since(Instant::now()))
    }

    pub fn fence(&self) {
        *self.local_status() = LeaseStatus::Fenced;
    }

    pub(super) fn matches(&self, binding: &EmbeddingServingBinding) -> bool {
        self.generation == binding.generation
            && self.revision == binding.revision
            && self.caught_up_watermark == binding.caught_up_watermark
    }

    fn local_status(&self) -> MutexGuard<'_, LeaseStatus> {
        self.status.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn local_deadline(status: &mut LeaseStatus) -> Result<Instant, Error> {
        match *status {
            LeaseStatus::Serving(deadline) if deadline > Instant::now() => Ok(deadline),
            LeaseStatus::Serving(_) => {
                *status = LeaseStatus::Fenced;
                Err(Error::LeaseExpired)
            }
            LeaseStatus::Pending | LeaseStatus::Fenced => Err(Error::LeaseLost),
        }
    }

    fn next_deadline(&self) -> Result<Instant, Error> {
        if self.duration.is_zero() {
            return Err(Error::InvalidLeaseDuration);
        }
        let margin = (self.duration / DEADLINE_MARGIN_DIVISOR).min(MAX_DEADLINE_MARGIN);
        Instant::now()
            .checked_add(self.duration - margin)
            .ok_or(Error::InvalidLeaseDuration)
    }

    fn finish_write(&self, deadline: Instant, updated: u64, renewing: bool) -> Result<(), Error> {
        let mut status = self.local_status();
        if updated != 1 || matches!(*status, LeaseStatus::Fenced) {
            *status = LeaseStatus::Fenced;
            return Err(Error::LeaseLost);
        }
        if renewing {
            Self::local_deadline(&mut status)?;
        }
        if deadline <= Instant::now() {
            *status = LeaseStatus::Fenced;
            return Err(Error::LeaseExpired);
        }
        *status = LeaseStatus::Serving(deadline);
        Ok(())
    }
}
