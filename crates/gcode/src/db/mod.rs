use anyhow::Context;
use gobby_core::write_fence::{WriteFence, sync};
use postgres::Client;
use std::sync::Arc;

use crate::schema;

mod communities;
mod ids;
mod local_callee;
mod pin_gaps;
mod queries;
mod resolution;

pub use communities::*;
pub use ids::*;
pub use local_callee::*;
pub use pin_gaps::*;
pub use queries::*;
pub use resolution::*;

/// Daemon indexing also checks local admission. A managed child uses the
/// capability-scoped database function to check the inherited fence.
/// For a child, the database detects epoch rotation. The launcher owns stop
/// and reaping when local daemon authority ends independently of that epoch.
#[derive(Clone)]
pub struct IndexLease(IndexAuthority);

#[derive(Clone)]
enum IndexAuthority {
    Managed {
        fence: WriteFence,
        active: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    },
    OverlayParent(OverlayParentRegistration),
}

#[derive(Clone)]
pub(crate) struct OverlayParentRegistration {
    pub(crate) machine_id: uuid::Uuid,
    pub(crate) project_id: uuid::Uuid,
    pub(crate) root: String,
}

#[derive(Debug)]
pub(crate) struct OverlayParentUnregistered;

impl std::fmt::Display for OverlayParentUnregistered {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("overlay parent registration is unavailable")
    }
}

impl std::error::Error for OverlayParentUnregistered {}

impl OverlayParentRegistration {
    pub(crate) fn require(&self, conn: &mut impl postgres::GenericClient) -> anyhow::Result<()> {
        self.require_with_query(conn, "SELECT 1 FROM project_checkouts WHERE machine_id = $1 AND project_id = $2 AND root_path = $3")
    }

    fn guard(&self, tx: &mut postgres::Transaction<'_>) -> anyhow::Result<()> {
        bound_index_lock_wait(tx)?;
        self.require_with_query(tx, "SELECT 1 FROM project_checkouts WHERE machine_id = $1 AND project_id = $2 AND root_path = $3 FOR SHARE")
    }

    fn require_with_query(
        &self,
        conn: &mut impl postgres::GenericClient,
        query: &str,
    ) -> anyhow::Result<()> {
        if conn
            .query_opt(query, &[&self.machine_id, &self.project_id, &self.root])?
            .is_none()
        {
            return Err(OverlayParentUnregistered.into());
        }
        Ok(())
    }
}

impl std::fmt::Debug for IndexLease {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("IndexLease")
    }
}

impl IndexLease {
    pub fn new(fence: WriteFence, active: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        Self(IndexAuthority::Managed {
            fence,
            active: Some(Arc::new(active)),
        })
    }

    pub(crate) fn for_child(fence: WriteFence) -> Self {
        Self(IndexAuthority::Managed {
            fence,
            active: None,
        })
    }

    pub(crate) fn for_overlay_parent(registration: OverlayParentRegistration) -> Self {
        Self(IndexAuthority::OverlayParent(registration))
    }

    pub fn check(&self) -> anyhow::Result<()> {
        if let IndexAuthority::Managed {
            active: Some(active),
            ..
        } = &self.0
        {
            anyhow::ensure!(active(), "lost lease");
        }
        Ok(())
    }

    pub(crate) fn guard(&self, tx: &mut postgres::Transaction<'_>) -> anyhow::Result<()> {
        self.check()?;
        let (fence, active) = match &self.0 {
            IndexAuthority::Managed { fence, active } => (fence, active),
            IndexAuthority::OverlayParent(registration) => return registration.guard(tx),
        };
        if active.is_none() {
            let refused = |_| anyhow::anyhow!("code index write fence refused");
            bound_index_lock_wait(tx).map_err(refused)?;
            let admitted: Option<bool> = tx
                .query_one(
                    "SELECT public.gobby_admit_code_index_write($1, $2)",
                    &[&fence.token(), &fence.epoch()],
                )
                .and_then(|row| row.try_get(0))
                .map_err(refused)?;
            anyhow::ensure!(admitted == Some(true), "code index write fence refused");
            return Ok(());
        }
        bound_index_lock_wait(tx)?;
        sync::guard(tx, fence)?;
        self.check()
    }

    /// Check before an external effect and release the lock before starting it.
    /// An effect already sent to a remote store cannot be rolled back here.
    pub fn admit(&self, conn: &mut Client) -> anyhow::Result<()> {
        transaction(conn, Some(self))?.rollback()?;
        Ok(())
    }
}

pub(crate) fn transaction<'a>(
    conn: &'a mut Client,
    lease: Option<&IndexLease>,
) -> anyhow::Result<postgres::Transaction<'a>> {
    let Some(lease) = lease else {
        return Ok(conn.transaction()?);
    };
    let mut tx = read_committed_transaction(conn)?;
    lease.guard(&mut tx)?;
    Ok(tx)
}

pub(crate) fn write_index<T>(
    conn: &mut Client,
    lease: Option<&IndexLease>,
    write: impl FnOnce(&mut postgres::Transaction<'_>) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    let mut tx = transaction(conn, lease)?;
    let value = write(&mut tx)?;
    if let Some(lease) = lease {
        lease.check()?;
    }
    tx.commit()?;
    Ok(value)
}

fn read_committed_transaction(
    conn: &mut Client,
) -> Result<postgres::Transaction<'_>, postgres::Error> {
    conn.build_transaction()
        .isolation_level(postgres::IsolationLevel::ReadCommitted)
        .start()
}

pub(crate) fn bound_index_lock_wait(
    tx: &mut postgres::Transaction<'_>,
) -> Result<(), postgres::Error> {
    // Match the freshness write path's bound so a row lock cannot strand a worker.
    tx.batch_execute("SET LOCAL lock_timeout = '5s'")
}

/// Open a connection for command paths that may write to the hub.
///
/// This currently shares the same connection logic as read-only callers, but
/// keeping the intent explicit preserves a routing point for future pools,
/// permissions, or replicas.
pub fn connect_readwrite(database_url: &str) -> anyhow::Result<Client> {
    let mut client = gobby_core::postgres::connect_readwrite(database_url)?;
    apply_session_settings(&mut client)?;
    schema::validate_runtime_schema(&mut client)?;
    Ok(client)
}

/// The settings every gcode session runs with.
pub(crate) fn apply_session_settings(client: &mut Client) -> Result<(), postgres::Error> {
    // pg_search's parallel BM25 scans can segfault a worker and restart the hub.
    // Keep the index enabled, but execute searches in this connection's leader.
    // A worktree overlay's plan is costed past `jit_above_cost`, and the hub's LLVM JIT can
    // fail to compile it ("failed to look up symbol"); gcode's lookups never gain from JIT.
    client.batch_execute("SET max_parallel_workers_per_gather = 0; SET jit = off")
}

/// Open the connection for freshness refreshes, which run under a try-lock and
/// must not wait on a row another session holds. Both bounds are session-level
/// and scoped to this connection: a lock wait past the timeout fails the refresh
/// (55P03) and a runaway statement is cancelled (57014).
pub fn connect_freshness_readwrite(database_url: &str) -> anyhow::Result<Client> {
    let mut client = connect_readwrite(database_url)?;
    client
        .batch_execute("SET lock_timeout = '5s'; SET statement_timeout = '60s'")
        .context("failed to bound the freshness refresh connection")?;
    Ok(client)
}

/// Open a connection for command paths that only read from the hub.
///
/// This currently shares the same connection logic as read-write callers, but
/// keeping the intent explicit preserves a routing point for future pools,
/// permissions, or replicas.
pub fn connect_readonly(database_url: &str) -> anyhow::Result<Client> {
    let mut client = gobby_core::postgres::connect_readonly(database_url)?;
    apply_session_settings(&mut client)?;
    schema::validate_runtime_schema(&mut client)?;
    Ok(client)
}

#[cfg(test)]
#[path = "session_tests.rs"]
mod session_tests;
