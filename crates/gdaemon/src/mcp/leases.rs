//! Schema leases recorded by a native `get_tool_schema`.
//!
//! A lease is one `"server:tool"` entry of the resolved caller session's `unlocked_tools`
//! variable, the entry Python's schema gate reads before a `call_tool`. The hub store
//! appends it with gcore's shared `unlocked_tools` write, under Python's lock key and with
//! Python's row delta. A lease that is not recorded (the write failed, or the session went
//! stale before it) leaves the answer unchanged, and is logged at warn and counted.

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_core::session_variables::{SessionVariableError, append_unlocked_tool};
use uuid::Uuid;

/// Why a lease was not written.
#[derive(Debug)]
pub enum LeaseError {
    /// The caller session id is not a session UUID.
    NotASession,
    /// The `unlocked_tools` write did not commit.
    Write(SessionVariableError),
}

impl fmt::Display for LeaseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotASession => f.write_str("the caller session id is not a session UUID"),
            Self::Write(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for LeaseError {}

/// Where leases are written.
pub trait LeaseStore: Send + Sync {
    /// Appends `entry` to session `session_id`'s `unlocked_tools`, once and in first-seen
    /// order.
    fn append<'a>(
        &'a self,
        session_id: &'a str,
        entry: &'a str,
    ) -> BoxFut<'a, Result<(), LeaseError>>;

    /// Observes a successful native list for a registered server.
    fn observe_server<'a>(
        &'a self,
        _session_id: &'a str,
        _server: &'a str,
    ) -> BoxFut<'a, Result<(), LeaseError>> {
        Box::pin(async { Ok(()) })
    }
}

/// The lease store on the hub: the `session_variables` row Python reads.
pub struct HubLeases {
    pool: Pool,
}

impl HubLeases {
    pub fn new(pool: Pool) -> Self {
        Self { pool }
    }
}

impl LeaseStore for HubLeases {
    fn append<'a>(
        &'a self,
        session_id: &'a str,
        entry: &'a str,
    ) -> BoxFut<'a, Result<(), LeaseError>> {
        Box::pin(async move {
            let session = Uuid::parse_str(session_id).map_err(|_| LeaseError::NotASession)?;
            append_unlocked_tool(&self.pool, session, entry)
                .await
                .map_err(LeaseError::Write)
        })
    }

    fn observe_server<'a>(
        &'a self,
        session_id: &'a str,
        server: &'a str,
    ) -> BoxFut<'a, Result<(), LeaseError>> {
        Box::pin(async move {
            let session = Uuid::parse_str(session_id).map_err(|_| LeaseError::NotASession)?;
            super::listed_servers::append(&self.pool, session, server)
                .await
                .map_err(LeaseError::Write)
        })
    }
}

/// The gateway's lease writer: a store and the count of leases it did not record.
pub struct Leases {
    store: Arc<dyn LeaseStore>,
    unrecorded: AtomicU64,
}

impl Leases {
    pub fn new(store: Arc<dyn LeaseStore>) -> Self {
        Self {
            store,
            unrecorded: AtomicU64::new(0),
        }
    }

    /// Records the lease of `server:tool` for caller session `session_id`. A failed write
    /// is logged at warn and counted; the caller's answer does not change.
    pub async fn record(&self, session_id: &str, server: &str, tool: &str) {
        let entry = format!("{server}:{tool}");
        if let Err(error) = self.store.append(session_id, &entry).await {
            self.unrecorded.fetch_add(1, Ordering::Relaxed);
            tracing::warn!("schema lease {entry} not recorded for session {session_id}: {error}");
        }
    }

    /// Records that the caller listed a registered server's tools natively.
    pub(super) async fn observe_server(&self, session_id: &str, server: &str) {
        if self.store.observe_server(session_id, server).await.is_err() {
            tracing::warn!(server, "native MCP list observation was not recorded");
        }
    }

    /// Counts the lease of `server:tool` as not recorded because its session went stale
    /// before the write, and logs it at warn.
    pub fn skip(&self, server: &str, tool: &str) {
        self.unrecorded.fetch_add(1, Ordering::Relaxed);
        tracing::warn!("schema lease {server}:{tool} not recorded: the session went stale");
    }

    /// How many leases were not recorded.
    pub fn unrecorded(&self) -> u64 {
        self.unrecorded.load(Ordering::Relaxed)
    }
}
