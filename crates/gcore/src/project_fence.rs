//! Admission for project-derived writes and project purge.

use std::{future::Future, sync::Arc, time::Duration};

use tokio::sync::OwnedSemaphorePermit;
use uuid::Uuid;

use crate::postgres_pool::{DedicatedSession, Pool, PoolError, Transaction, TransactionError};

// The prepared Python fence uses these same keys and hash seed.
const GLOBAL_KEY: &str = "gobby:project-write-fence:v1:global";
const PROJECT_PREFIX: &str = "gobby:project-write-fence:v1:project:";

#[derive(Debug, thiserror::Error)]
pub enum ProjectFenceError {
    #[error(transparent)]
    Pool(#[from] PoolError),
    #[error("PostgreSQL project write fence query failed")]
    Database(#[from] tokio_postgres::Error),
    #[error("a project purge is in progress")]
    Busy,
    #[error("project {0} is absent or deleted")]
    MissingProject(Uuid),
    #[error("timed out draining derived writers for project {0}")]
    DrainTimeout(Uuid),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Scope {
    Project(Uuid),
    Global,
    Exclusive,
}

struct FenceSession {
    // Drop the dedicated connection before returning the reserve slot.
    connection: DedicatedSession,
    _slot: OwnedSemaphorePermit,
}

struct PendingExclusive {
    pool: Arc<Pool>,
    session: Option<Arc<FenceSession>>,
    runtime: tokio::runtime::Handle,
}

impl Drop for PendingExclusive {
    fn drop(&mut self) {
        if let Some(session) = self.session.take() {
            let pool = Arc::clone(&self.pool);
            self.runtime.spawn(async move {
                pool.cancel_project_fence_query(session.connection.cancel_token())
                    .await;
                drop(session);
            });
        }
    }
}

struct Admission {
    pool: Arc<Pool>,
    scope: Scope,
    session: Option<Arc<FenceSession>>,
    parent: Option<Arc<Admission>>,
}

tokio::task_local! {
    static ADMISSION: Arc<Admission>;
}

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
        project_id: Uuid,
        work: impl Future<Output = T>,
    ) -> Result<T, ProjectFenceError> {
        self.shared(Scope::Project(project_id), work).await
    }

    /// Run a derived write whose work can touch multiple projects.
    pub async fn global_writer<T>(
        &self,
        work: impl Future<Output = T>,
    ) -> Result<T, ProjectFenceError> {
        self.shared(Scope::Global, work).await
    }

    /// Run a top-level derived writer on the session holding its project admission.
    /// The callback owns transaction sequencing and must finish before admission is released.
    pub async fn writer_on_session<T>(
        &self,
        project_id: Option<Uuid>,
        work: impl AsyncFnOnce(&mut DedicatedSession) -> T,
    ) -> Result<T, ProjectFenceError> {
        let parent = ADMISSION.try_with(Arc::clone).ok();
        if self.owned_admissions(&parent).next().is_some() {
            return Err(ProjectFenceError::Busy);
        }
        let scope = project_id.map_or(Scope::Global, Scope::Project);
        let mut session = self.session().await?;
        Self::lock_shared(&session, &shared_key(scope)).await?;
        Self::require_live_project(&session, scope).await?;
        let admission = self.admission(scope, None, parent);
        let result = ADMISSION
            .scope(admission, work(&mut session.connection))
            .await;
        self.release(&session, "SELECT pg_advisory_unlock_all()", &[])
            .await;
        Ok(result)
    }

    /// Drain global and target-project writers, then keep both gates until work completes.
    pub async fn exclusive<T>(
        &self,
        project_id: Uuid,
        timeout: Duration,
        work: impl Future<Output = T>,
    ) -> Result<T, ProjectFenceError> {
        let parent = ADMISSION.try_with(Arc::clone).ok();
        if self.owned_admissions(&parent).next().is_some() {
            return Err(ProjectFenceError::Busy);
        }
        let started = tokio::time::Instant::now();
        let session = tokio::time::timeout(timeout, async {
            let session = Arc::new(self.session().await?);
            let remaining = timeout.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                return Err(ProjectFenceError::DrainTimeout(project_id));
            }
            // PostgreSQL accepts positive whole milliseconds up to a signed int.
            let timeout_ms = remaining.as_millis().clamp(1, i32::MAX as u128).to_string();
            session.connection.query(
                "SELECT set_config('statement_timeout', $1, false)",
                &[&timeout_ms],
            ).await?;
            let mut pending = PendingExclusive {
                pool: Arc::clone(&self.pool),
                session: Some(Arc::clone(&session)),
                runtime: tokio::runtime::Handle::current(),
            };
            // One statement applies the server deadline across both locks.
            // Once the wait ends the dedicated backend can notice disconnect.
            let result = session.connection.query(
                "WITH global_gate AS MATERIALIZED (SELECT pg_advisory_lock(hashtextextended($1, 0))) \
                 SELECT pg_advisory_lock(hashtextextended($2, 0)) FROM global_gate",
                &[&GLOBAL_KEY, &project_key(project_id)],
            ).await;
            pending.session = None;
            if let Err(error) = result {
                if error.code() == Some(&tokio_postgres::error::SqlState::QUERY_CANCELED) {
                    return Err(ProjectFenceError::DrainTimeout(project_id));
                }
                return Err(error.into());
            }
            Ok::<_, ProjectFenceError>(session)
        })
        .await
        .map_err(|_| ProjectFenceError::DrainTimeout(project_id))??;
        Ok(self.run(Scope::Exclusive, session, parent, work).await)
    }

    /// Run a write transaction under the project fence. The same connection
    /// holds both advisory locks and any row locks the callback needs. Work
    /// that uses the pool can use the connection reserved for ordinary work.
    pub async fn exclusive_transaction<T, E>(
        &self,
        project_id: Uuid,
        timeout: Duration,
        work: impl AsyncFnOnce(&Transaction<'_>) -> Result<T, E>,
    ) -> Result<T, E>
    where
        E: From<ProjectFenceError> + From<TransactionError>,
    {
        let parent = ADMISSION.try_with(Arc::clone).ok();
        if self.owned_admissions(&parent).next().is_some() {
            return Err(ProjectFenceError::Busy.into());
        }
        if timeout.is_zero() {
            return Err(ProjectFenceError::DrainTimeout(project_id).into());
        }
        let _slot = tokio::time::timeout(
            self.pool.acquire_timeout(),
            self.pool.project_fence_permit(),
        )
        .await
        .map_err(|_| ProjectFenceError::Pool(PoolError::AcquireTimeout))?
        .map_err(ProjectFenceError::from)?;
        let timeout_ms = timeout.as_millis().clamp(1, i32::MAX as u128);
        let project = project_key(project_id);
        // Only a fixed namespace, a typed UUID and an integer enter this SQL.
        // Acquire global before project in one bounded statement, matching the
        // session fence. The daemon authority prelude follows the local prelude.
        let prelude = format!(
            "SET TRANSACTION ISOLATION LEVEL READ COMMITTED;
             SET LOCAL statement_timeout = '{timeout_ms}ms';
             WITH global_gate AS MATERIALIZED
                (SELECT pg_advisory_xact_lock(hashtextextended('{GLOBAL_KEY}', 0)))
             SELECT pg_advisory_xact_lock(hashtextextended('{project}', 0)) FROM global_gate;
             SET LOCAL statement_timeout TO DEFAULT"
        );
        let admission = self.admission(Scope::Exclusive, None, parent);
        self.pool
            .transaction_with_local(Some(&prelude), None, async |tx| {
                ADMISSION.scope(admission, work(tx)).await
            })
            .await
    }

    /// Wait for shared write admission on one project. The callback owns any
    /// existence and liveness checks, including when it creates the project.
    pub async fn shared_transaction<T, E>(
        &self,
        project_id: Uuid,
        timeout: Duration,
        work: impl AsyncFnOnce(&Transaction<'_>) -> Result<T, E>,
    ) -> Result<T, E>
    where
        E: From<ProjectFenceError> + From<TransactionError>,
    {
        let parent = ADMISSION.try_with(Arc::clone).ok();
        if self.owned_admissions(&parent).next().is_some() {
            return Err(ProjectFenceError::Busy.into());
        }
        if timeout.is_zero() {
            return Err(TransactionError::DeadlinePassed.into());
        }
        let _slot = tokio::time::timeout(
            self.pool.acquire_timeout(),
            self.pool.project_fence_permit(),
        )
        .await
        .map_err(|_| ProjectFenceError::Pool(PoolError::AcquireTimeout))?
        .map_err(ProjectFenceError::from)?;
        let timeout_ms = timeout.as_millis().clamp(1, i32::MAX as u128);
        let project = project_key(project_id);
        // Both locks are shared and transaction-scoped. Taking the global key
        // first excludes a global drain, even when its project differs.
        let prelude = format!(
            "SET TRANSACTION ISOLATION LEVEL READ COMMITTED;
             SET LOCAL statement_timeout = '{timeout_ms}ms';
             WITH global_gate AS MATERIALIZED
                (SELECT pg_advisory_xact_lock_shared(hashtextextended('{GLOBAL_KEY}', 0)))
             SELECT pg_advisory_xact_lock_shared(hashtextextended('{project}', 0)) FROM global_gate;
             SET LOCAL statement_timeout TO DEFAULT"
        );
        let admission = self.admission(Scope::Project(project_id), None, parent);
        self.pool
            .transaction_with_local(Some(&prelude), None, async |tx| {
                ADMISSION.scope(admission, work(tx)).await
            })
            .await
    }

    async fn shared<T>(
        &self,
        scope: Scope,
        work: impl Future<Output = T>,
    ) -> Result<T, ProjectFenceError> {
        let parent = ADMISSION.try_with(Arc::clone).ok();
        let mut existing = None;
        for admission in self.owned_admissions(&parent) {
            if admission.scope == Scope::Exclusive {
                return Err(ProjectFenceError::Busy);
            }
            if admission.scope == Scope::Global || admission.scope == scope {
                return Ok(work.await);
            }
            existing = admission.session.as_ref();
        }

        let key = shared_key(scope);
        let nested = existing.is_some();
        let session = match existing {
            Some(session) => Arc::clone(session),
            None => Arc::new(self.session().await?),
        };
        Self::lock_shared(&session, &key).await?;
        let result = async {
            Self::require_live_project(&session, scope).await?;
            if nested {
                let admission = self.admission(scope, Some(Arc::clone(&session)), parent);
                Ok(ADMISSION.scope(admission, work).await)
            } else {
                Ok(self.run(scope, Arc::clone(&session), parent, work).await)
            }
        }
        .await;
        if nested {
            // A cancelled nested operation can leave a lock on the root session.
            // The root clears all locks before its slot is released.
            self.release(
                &session,
                "SELECT pg_advisory_unlock_shared(hashtextextended($1, 0))",
                &[&key],
            )
            .await;
        }
        result
    }

    async fn lock_shared(session: &FenceSession, key: &str) -> Result<(), ProjectFenceError> {
        let granted: bool = session
            .connection
            .query(
                "SELECT pg_try_advisory_lock_shared(hashtextextended($1, 0))",
                &[&key],
            )
            .await?[0]
            .try_get(0)?;
        if !granted {
            return Err(ProjectFenceError::Busy);
        }
        Ok(())
    }

    async fn require_live_project(
        session: &FenceSession,
        scope: Scope,
    ) -> Result<(), ProjectFenceError> {
        if let Scope::Project(project_id) = scope {
            let live: bool = session
                .connection
                .query(
                    "SELECT EXISTS (SELECT 1 FROM projects WHERE id = $1 AND deleted_at IS NULL)",
                    &[&project_id],
                )
                .await?[0]
                .try_get(0)?;
            if !live {
                return Err(ProjectFenceError::MissingProject(project_id));
            }
        }
        Ok(())
    }

    fn owned_admissions<'a>(
        &'a self,
        parent: &'a Option<Arc<Admission>>,
    ) -> impl Iterator<Item = &'a Admission> {
        std::iter::successors(parent.as_deref(), |admission| admission.parent.as_deref())
            .filter(|admission| Arc::ptr_eq(&admission.pool, &self.pool))
    }

    async fn session(&self) -> Result<FenceSession, PoolError> {
        let (connection, slot) = self.pool.project_fence_session().await?;
        Ok(FenceSession {
            connection,
            _slot: slot,
        })
    }

    fn admission(
        &self,
        scope: Scope,
        session: Option<Arc<FenceSession>>,
        parent: Option<Arc<Admission>>,
    ) -> Arc<Admission> {
        Arc::new(Admission {
            pool: Arc::clone(&self.pool),
            scope,
            session,
            parent,
        })
    }

    async fn run<T>(
        &self,
        scope: Scope,
        session: Arc<FenceSession>,
        parent: Option<Arc<Admission>>,
        work: impl Future<Output = T>,
    ) -> T {
        let output = ADMISSION
            .scope(
                self.admission(scope, Some(Arc::clone(&session)), parent),
                work,
            )
            .await;
        self.release(&session, "SELECT pg_advisory_unlock_all()", &[])
            .await;
        output
    }

    async fn release(
        &self,
        session: &FenceSession,
        sql: &str,
        params: &[&(dyn tokio_postgres::types::ToSql + Sync)],
    ) {
        // A failed unlock cannot recycle this connection. Let the root drop
        // close it, while preserving the result of work that already ran.
        let _ = tokio::time::timeout(
            self.pool.acquire_timeout(),
            session.connection.query(sql, params),
        )
        .await;
    }
}

fn project_key(project_id: Uuid) -> String {
    format!("{PROJECT_PREFIX}{project_id}")
}

fn shared_key(scope: Scope) -> String {
    match scope {
        Scope::Project(project_id) => project_key(project_id),
        Scope::Global | Scope::Exclusive => GLOBAL_KEY.to_owned(),
    }
}
