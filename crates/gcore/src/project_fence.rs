//! Admission for project-derived writes and project purge.

use std::{future::Future, sync::Arc};

use uuid::Uuid;

use crate::postgres_pool::{Pool, PoolError};

/// Shared project write admission backed by the operation pool.
pub struct ProjectWriteFence {
    pool: Arc<Pool>,
}

impl ProjectWriteFence {
    pub fn new(pool: Arc<Pool>) -> Self {
        Self { pool }
    }

    /// Run a derived write in the given project's scope.
    pub async fn writer<T>(
        &self,
        _project_id: Uuid,
        work: impl Future<Output = T>,
    ) -> Result<T, PoolError> {
        let _session = self.pool.dedicated_session().await?;
        Ok(work.await)
    }

    /// Run a derived write whose work can touch multiple projects.
    pub async fn global_writer<T>(&self, work: impl Future<Output = T>) -> Result<T, PoolError> {
        let _session = self.pool.dedicated_session().await?;
        Ok(work.await)
    }
}
