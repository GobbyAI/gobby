//! Async PostgreSQL connection pool for the native daemon (`postgres-pool`).
//!
//! `RecyclingMethod::Fast` resets no session state, so the `post_create` and
//! `post_recycle` hooks establish and re-verify the runtime role, UTC, and the
//! configured application name on every checkout; a connection that fails
//! verification is discarded. `Pool::get` owns the only deadline, because
//! deadpool's own timeouts do not enclose its hooks.

mod checkout;
mod config;
mod fence;
mod listen;
mod refusal;
mod row;
mod session;
mod transaction;

pub use checkout::PooledClient;
pub use fence::{FenceCapture, LimitedTurn};
pub use listen::{ListenError, NotificationListener};
pub use refusal::statement_refusal;
pub use row::{FromRow, RowError};
pub use session::DedicatedSession;
#[cfg(feature = "bounded-scope-park")]
pub use transaction::park;
pub use transaction::{
    Armed, BoundedError, BoundedScope, LockTarget, Origin, Refusal, Savepoint, Stage, Transaction,
    TransactionError,
};

use std::sync::Arc;
#[cfg(test)]
use std::sync::atomic::AtomicBool;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use deadpool_postgres::{Hook, HookError, ManagerConfig, RecyclingMethod, Runtime};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_postgres::Client;

use crate::database_concurrency::MINIMUM_SHARE;

const RUNTIME_ROLE: &str = "gobby_daemon_runtime";
const APPLICATION_NAME_PREFIX: &str = "gobby-gdaemon";

/// The registry key whose value bounds `post_recycle`, in milliseconds.
pub const RECYCLE_TIMEOUT_KEY: &str = "database_concurrency.pool_recycle_timeout_ms";

/// The registry default of [`RECYCLE_TIMEOUT_KEY`].
pub fn default_recycle_timeout() -> Duration {
    let millis = crate::config::exact_key_default(RECYCLE_TIMEOUT_KEY)
        .and_then(serde_json::Value::as_u64)
        .expect("the embedded runtime contract gives the pool recycle timeout an integer default");
    Duration::from_millis(millis)
}

/// Sizing and identity for one native pool.
#[derive(Debug, Clone)]
pub struct PoolSettings {
    /// The native share of the connection budget; at least 2.
    pub max_size: usize,
    /// Must start with `gobby-gdaemon`.
    pub application_name: String,
    /// Bound on one whole checkout: slot wait, connect, and session hooks.
    pub acquire_timeout: Duration,
}

#[derive(thiserror::Error)]
pub enum PoolError {
    #[error(
        "the native PostgreSQL pool share is {actual} connections; at least {minimum} are required"
    )]
    NativeShareTooSmall { actual: usize, minimum: usize },
    #[error("pooled application_name `{0}` must be printable ASCII starting with `gobby-gdaemon`")]
    InvalidApplicationName(String),
    #[error("invalid PostgreSQL pool configuration")]
    InvalidConfig(#[source] anyhow::Error),
    #[error("the Gobby PostgreSQL hub is unavailable")]
    Unavailable {
        endpoint: String,
        #[source]
        source: tokio_postgres::Error,
    },
    #[error("the Gobby PostgreSQL hub cannot run pooled sessions as gobby_daemon_runtime")]
    RuntimeRoleUnavailable {
        endpoint: String,
        #[source]
        source: HookError,
    },
    #[error("timed out acquiring a pooled PostgreSQL connection")]
    AcquireTimeout,
    #[error("hook cutoff expired before PostgreSQL checkout completed")]
    CheckoutCutoff { attempted: bool },
    #[error("the PostgreSQL pool is closed")]
    Closed,
}

impl std::fmt::Debug for PoolError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self, formatter)
    }
}

/// A bounded pool whose every checkout runs as `gobby_daemon_runtime` in UTC.
pub struct Pool {
    inner: deadpool_postgres::Pool,
    project_fence_slots: Arc<Semaphore>,
    tls: Option<postgres_openssl::MakeTlsConnector>,
    acquire_timeout: Duration,
    acquire_override_ms: AtomicU64,
    endpoint: String,
    listen_config: Arc<tokio_postgres::Config>,
    listen_session: SessionHook,
    /// How long `post_recycle` may take, in milliseconds. A connection whose reset outlasts
    /// it, such as one dropped while its statement still runs, is discarded.
    recycle_timeout_ms: Arc<AtomicU64>,
    /// Cut reads whose end the server did not confirm in time.
    failed_cancels: Arc<AtomicU64>,

    /// What this pool's guarded transactions are bound to.
    fence: Arc<fence::FenceSlot>,
    #[cfg(test)]
    create_stall: Arc<AtomicBool>,
    #[cfg(test)]
    recycle_stall: Arc<AtomicBool>,
    /// One-shot gate: the next rollback signals it once its guard is armed,
    /// then suspends before `ROLLBACK`, so a test can cancel it there.
    #[cfg(test)]
    rollback_gate: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
}

impl Pool {
    /// Build a pool without connecting; the first checkout opens the first connection.
    pub fn build(database_url: &str, settings: PoolSettings) -> Result<Self, PoolError> {
        validate_share(settings.max_size)?;
        // The server rewrites bytes outside printable ASCII, which would fail
        // every verification.
        let name = &settings.application_name;
        if !name.starts_with(APPLICATION_NAME_PREFIX)
            || !name.bytes().all(|b| (b' '..=b'~').contains(&b))
        {
            return Err(PoolError::InvalidApplicationName(settings.application_name));
        }
        let target =
            config::ConnectTarget::parse(database_url, name).map_err(PoolError::InvalidConfig)?;
        let tls = target.connector().map_err(PoolError::InvalidConfig)?;
        let manager = target.manager(
            ManagerConfig {
                recycling_method: RecyclingMethod::Fast,
            },
            tls.clone(),
        );
        let create = SessionHook::new(name);
        let recycle = SessionHook::new(name);
        #[cfg(test)]
        let (create_stall, recycle_stall) = (create.stall.clone(), recycle.stall.clone());
        let recycle_timeout_ms = Arc::new(AtomicU64::new(millis(default_recycle_timeout())));
        let recycle_bound = Arc::clone(&recycle_timeout_ms);
        let inner = deadpool_postgres::Pool::builder(manager)
            .max_size(settings.max_size)
            .runtime(Runtime::Tokio1)
            .post_create(Hook::async_fn(move |client, _| {
                let hook = create.clone();
                Box::pin(async move { hook.establish(client).await })
            }))
            .post_recycle(Hook::async_fn(move |client, _| {
                let hook = recycle.clone();
                let bound = Duration::from_millis(recycle_bound.load(Ordering::Relaxed));
                // An error discards the connection; deadpool then opens a fresh one.
                Box::pin(async move {
                    tokio::time::timeout(bound, hook.restore(client))
                        .await
                        .unwrap_or_else(|_| {
                            log::debug!(
                                "discarding a pooled connection whose reset outlasted {bound:?}"
                            );
                            Err(HookError::message("the connection reset timed out"))
                        })
                })
            }))
            .build()
            .map_err(|error| PoolError::InvalidConfig(error.into()))?;
        Ok(Self {
            inner,
            project_fence_slots: Arc::new(Semaphore::new(settings.max_size - 1)),
            tls,
            acquire_timeout: settings.acquire_timeout,
            acquire_override_ms: AtomicU64::new(0),
            endpoint: target.endpoint,
            listen_config: Arc::new(target.config),
            listen_session: SessionHook::new(name),
            recycle_timeout_ms,
            failed_cancels: Arc::default(),
            fence: Arc::default(),
            #[cfg(test)]
            create_stall,
            #[cfg(test)]
            recycle_stall,
            #[cfg(test)]
            rollback_gate: Default::default(),
        })
    }

    /// Apply the startup share to this pool before work is admitted. A pool starts at
    /// the default share and can grow without reserving storage for idle connections.
    pub fn grow_at_startup(&self, max_size: usize) -> Result<(), PoolError> {
        validate_share(max_size)?;
        let current = self.inner.status().max_size;
        if max_size > current {
            self.inner.resize(max_size);
            self.project_fence_slots.add_permits(max_size - current);
        }
        Ok(())
    }

    /// Bound every later `post_recycle` by `timeout`, which [`RECYCLE_TIMEOUT_KEY`] sets.
    pub fn set_recycle_timeout(&self, timeout: Duration) {
        self.recycle_timeout_ms
            .store(millis(timeout).max(1), Ordering::Relaxed);
    }

    /// The bound each `post_recycle` currently runs under.
    pub fn recycle_timeout(&self) -> Duration {
        Duration::from_millis(self.recycle_timeout_ms.load(Ordering::Relaxed))
    }

    /// How many cut reads ended without the server's word that their statement is over. Such a
    /// statement can still run there after its connection has left the pool.
    pub fn failed_cancels(&self) -> u64 {
        self.failed_cancels.load(Ordering::Relaxed)
    }

    /// Pool size and idle connections, for observation.
    pub fn status(&self) -> deadpool_postgres::Status {
        self.inner.status()
    }

    /// The configured time budget for acquiring a pool connection.
    pub fn acquire_timeout(&self) -> Duration {
        match self.acquire_override_ms.load(Ordering::Relaxed) {
            0 => self.acquire_timeout,
            millis => Duration::from_millis(millis),
        }
    }

    /// Set the startup-configured acquisition bound in milliseconds.
    pub fn set_acquire_timeout_ms(&self, millis: std::num::NonZeroU64) {
        self.acquire_override_ms
            .store(millis.get(), Ordering::Relaxed);
    }

    pub(crate) async fn cancel_project_fence_query(&self, token: tokio_postgres::CancelToken) {
        // A CancelRequest is a separate protocol connection, with the same TLS
        // policy as the original connection. The server deadline is the fallback.
        let cancel = checkout::cancel(token, self.tls.as_ref());
        let _ = tokio::time::timeout(self.acquire_timeout, cancel).await;
    }

    /// Reserve fence capacity before a connection checkout.
    pub(crate) async fn project_fence_permit(&self) -> Result<OwnedSemaphorePermit, PoolError> {
        Arc::clone(&self.project_fence_slots)
            .acquire_owned()
            .await
            .map_err(|_| PoolError::Closed)
    }

    /// Reserve a fence slot before checkout, leaving capacity for ordinary work.
    pub(crate) async fn project_fence_session(
        &self,
    ) -> Result<(DedicatedSession, OwnedSemaphorePermit), PoolError> {
        tokio::time::timeout(self.acquire_timeout(), async {
            let slot = self.project_fence_permit().await?;
            let session = self.dedicated_session().await?;
            Ok((session, slot))
        })
        .await
        .map_err(|_| PoolError::AcquireTimeout)?
    }

    /// The checkout behind [`Pool::get`], for an owner that ends its wait and
    /// settles the connection itself.
    async fn checkout(&self) -> Result<deadpool_postgres::Client, PoolError> {
        let checkout = tokio::time::timeout(self.acquire_timeout(), self.inner.get()).await;
        match checkout.map_err(|_| PoolError::AcquireTimeout)? {
            Ok(client) => Ok(client),
            Err(deadpool_postgres::PoolError::Backend(source)) => Err(PoolError::Unavailable {
                endpoint: self.endpoint.clone(),
                source,
            }),
            Err(deadpool_postgres::PoolError::PostCreateHook(source)) => {
                Err(PoolError::RuntimeRoleUnavailable {
                    endpoint: self.endpoint.clone(),
                    source,
                })
            }
            // Unreachable with deadpool's timeouts unset and a runtime set.
            Err(deadpool_postgres::PoolError::Timeout(_)) => Err(PoolError::AcquireTimeout),
            Err(
                deadpool_postgres::PoolError::Closed
                | deadpool_postgres::PoolError::NoRuntimeSpecified,
            ) => Err(PoolError::Closed),
        }
    }
}

fn validate_share(max_size: usize) -> Result<(), PoolError> {
    let minimum = MINIMUM_SHARE as usize;
    if max_size < minimum {
        return Err(PoolError::NativeShareTooSmall {
            actual: max_size,
            minimum,
        });
    }
    Ok(())
}

/// Whole milliseconds, saturating.
fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

#[derive(Debug, thiserror::Error)]
#[error("invalid SQL identifier: {0:?}")]
pub struct IdentifierError(pub String);

/// Double-quote `name` for SQL text; only `^[A-Za-z_][A-Za-z0-9_]*$` is
/// accepted, as the Python daemon's `validate_identifier` does.
pub fn quote_identifier(name: &str) -> Result<String, IdentifierError> {
    let mut bytes = name.bytes();
    let valid = matches!(bytes.next(), Some(byte) if byte.is_ascii_alphabetic() || byte == b'_')
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_');
    if valid {
        Ok(format!("\"{name}\""))
    } else {
        Err(IdentifierError(name.to_owned()))
    }
}

/// One hook's session invariants.
#[derive(Clone, Debug)]
struct SessionHook {
    application_name: Arc<str>,
    #[cfg(test)]
    stall: Arc<AtomicBool>,
}

impl SessionHook {
    fn new(application_name: &str) -> Self {
        Self {
            application_name: application_name.into(),
            #[cfg(test)]
            stall: Arc::default(),
        }
    }

    /// `post_create`: take the runtime role and UTC, then verify.
    async fn establish(&self, client: &Client) -> Result<(), HookError> {
        #[cfg(test)]
        self.stall_if_set(client).await?;
        client
            .batch_execute("SET ROLE gobby_daemon_runtime; SET TIME ZONE 'UTC'")
            .await
            .map_err(HookError::Backend)?;
        self.verify(client).await
    }

    /// `post_recycle`: end a borrower's transaction, undo its time zone or
    /// name change, then verify.
    async fn restore(&self, client: &Client) -> Result<(), HookError> {
        #[cfg(test)]
        self.stall_if_set(client).await?;
        // BEGIN; ROLLBACK: silent when idle, ends an open transaction, discards an aborted one.
        client
            .batch_execute("BEGIN; ROLLBACK; SET TIME ZONE 'UTC'")
            .await
            .map_err(HookError::Backend)?;
        client
            .execute(
                "SELECT set_config('application_name', $1, false)",
                &[&&*self.application_name],
            )
            .await
            .map_err(HookError::Backend)?;
        self.verify(client).await
    }

    /// Autocommit check of role, time zone, and application name.
    async fn verify(&self, client: &Client) -> Result<(), HookError> {
        let row = client
            .query_one(
                "SELECT current_user, current_setting('TimeZone'), \
                 current_setting('application_name')",
                &[],
            )
            .await
            .map_err(HookError::Backend)?;
        let session: (String, String, String) = (
            row.try_get(0).map_err(HookError::Backend)?,
            row.try_get(1).map_err(HookError::Backend)?,
            row.try_get(2).map_err(HookError::Backend)?,
        );
        if (session.0.as_str(), session.1.as_str(), session.2.as_str())
            == (RUNTIME_ROLE, "UTC", &*self.application_name)
        {
            return Ok(());
        }
        Err(HookError::message(format!(
            "pooled session runs as {} in {} named {}",
            session.0, session.1, session.2
        )))
    }

    /// Test probe: hold the hook in `pg_sleep(30)` while the flag is set.
    #[cfg(test)]
    async fn stall_if_set(&self, client: &Client) -> Result<(), HookError> {
        if self.stall.load(Ordering::SeqCst) {
            client
                .batch_execute("SELECT pg_sleep(30)")
                .await
                .map_err(HookError::Backend)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
