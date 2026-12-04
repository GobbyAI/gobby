//! Shared Sessions service binding for the daemon's transport adapters.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::machine::read_local_machine_id;
use gobby_core::postgres_pool::{Pool, RowError, TransactionError};
use gobby_core::route_family::BoxFut;
use gobby_sessions::git_views::{CheckoutRead, CheckoutSession, Workspace};
use gobby_sessions::hub_reads::HubSessions;
use gobby_sessions::mcp::SessionsTools;
use gobby_sessions::model::TaskRefs;
use gobby_sessions::ports::{ProjectScope, TaskRead, Worktree};
use gobby_sessions::{SESSIONS, SessionServices};
use uuid::Uuid;

pub fn services() -> Option<&'static SessionServices> {
    SESSIONS.services()
}

/// The Sessions MCP read tools over the serve pool.
pub fn tools(pool: &Arc<Pool>) -> SessionsTools {
    let tasks = Arc::new(PoolTaskRead {
        pool: Arc::clone(pool),
    });
    let checkouts = Arc::new(PoolCheckoutRead {
        pool: Arc::clone(pool),
    });
    SessionsTools::new(Arc::clone(pool), tasks, checkouts, read_local_machine_id)
}

/// The Sessions tool of the hub server over the serve pool.
pub fn hub_tools(pool: &Arc<Pool>) -> HubSessions {
    HubSessions::new(Arc::clone(pool))
}

/// Interim checkout reads over the serve pool. Only the primary checkout is bound, the
/// one the commits tool reads; the dormant changes routes wait for the isolated one.
struct PoolCheckoutRead {
    pool: Arc<Pool>,
}

impl CheckoutRead for PoolCheckoutRead {
    fn isolated_workspace(
        &self,
        _session: CheckoutSession,
        _scope: ProjectScope,
    ) -> BoxFut<'_, Result<Option<Workspace>, DomainError>> {
        unbound()
    }

    fn primary_checkout(
        &self,
        project_id: Uuid,
        machine_id: Uuid,
    ) -> BoxFut<'_, Result<Option<PathBuf>, DomainError>> {
        Box::pin(async move {
            let root: Option<String> = self
                .pool
                .transaction(None, async |tx| {
                    let row = tx
                        .query_opt(
                            "SELECT root_path FROM project_checkouts
                             WHERE machine_id = $1 AND project_id = $2",
                            &[&machine_id, &project_id],
                        )
                        .await?;
                    let root = row.map(|row| row.try_get(0)).transpose();
                    root.map_err(|error| TransactionError::from(RowError::from(error)))
                })
                .await
                .map_err(DomainError::internal)?;
            Ok(root.map(PathBuf::from))
        })
    }
}

/// One row per (session, role), as Python's `fetch_task_refs_by_session`. A null
/// `$2` reads every project; tasks without a sequence number are skipped.
const TASK_REFS: &str = "
    SELECT session_id, role, array_agg(seq_num ORDER BY seq_num) AS seq_nums
    FROM (
        SELECT claimed_by_session_id AS session_id, 'claimed' AS role, seq_num, project_id
        FROM tasks WHERE claimed_by_session_id = ANY($1)
        UNION ALL
        SELECT created_in_session_id, 'created', seq_num, project_id
        FROM tasks WHERE created_in_session_id = ANY($1)
        UNION ALL
        SELECT closed_in_session_id, 'closed', seq_num, project_id
        FROM tasks WHERE closed_in_session_id = ANY($1)
    ) AS refs
    WHERE seq_num IS NOT NULL AND ($2::uuid IS NULL OR project_id = $2)
    GROUP BY session_id, role";

/// Interim Sessions task reads over the serve pool, until Tasks publishes its own.
/// Only task refs are bound; every other read answers unavailable.
struct PoolTaskRead {
    pool: Arc<Pool>,
}

fn unbound<'a, T: Send + 'a>() -> BoxFut<'a, Result<T, DomainError>> {
    Box::pin(async {
        Err(DomainError::new(
            DomainErrorClass::Unavailable,
            "this session owner read is not bound yet",
        ))
    })
}

impl TaskRead for PoolTaskRead {
    fn task_refs_by_session<'a>(
        &'a self,
        session_ids: &'a [Uuid],
        scope: ProjectScope,
    ) -> BoxFut<'a, Result<BTreeMap<Uuid, TaskRefs>, DomainError>> {
        Box::pin(async move {
            // Every requested session answers, with empty lists when it has no tasks.
            let empty = || Some(Some(Vec::new()));
            let mut refs: BTreeMap<Uuid, TaskRefs> = session_ids
                .iter()
                .map(|&id| {
                    let none = TaskRefs {
                        claimed_task_refs: empty(),
                        created_task_refs: empty(),
                        closed_task_refs: empty(),
                    };
                    (id, none)
                })
                .collect();
            if refs.is_empty() {
                return Ok(refs);
            }
            let project = match scope {
                ProjectScope::Unconfined => None,
                ProjectScope::Confined(project) => Some(project),
            };
            let rows: Vec<(Uuid, String, Vec<i32>)> = self
                .pool
                .transaction(None, async |tx| {
                    tx.query(TASK_REFS, &[&session_ids, &project])
                        .await?
                        .iter()
                        .map(|row| Ok((row.try_get(0)?, row.try_get(1)?, row.try_get(2)?)))
                        .collect::<Result<_, RowError>>()
                        .map_err(TransactionError::from)
                })
                .await
                .map_err(DomainError::internal)?;
            for (session, role, numbers) in rows {
                if let Some(entry) = refs.get_mut(&session) {
                    let field = match role.as_str() {
                        "claimed" => &mut entry.claimed_task_refs,
                        "created" => &mut entry.created_task_refs,
                        _ => &mut entry.closed_task_refs,
                    };
                    *field = Some(Some(numbers));
                }
            }
            Ok(refs)
        })
    }

    fn sessions_with_task_refs(
        &self,
        _task_ref: i32,
        _scope: ProjectScope,
    ) -> BoxFut<'_, Result<Vec<Uuid>, DomainError>> {
        unbound()
    }

    fn closed_task_count(
        &self,
        _session_id: Uuid,
        _scope: ProjectScope,
    ) -> BoxFut<'_, Result<i64, DomainError>> {
        unbound()
    }

    fn checkout_worktree(
        &self,
        _session_id: Uuid,
        _scope: ProjectScope,
    ) -> BoxFut<'_, Result<Option<Worktree>, DomainError>> {
        unbound()
    }
}
