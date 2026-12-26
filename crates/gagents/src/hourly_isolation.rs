//! Machine-scoped maintenance for worktree and clone registrations.

mod reconciliation;
#[cfg(test)]
mod tests;

use std::{
    collections::HashSet,
    io,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use gobby_core::{
    domain_error::DomainError,
    family::FamilyContext,
    machine::read_machine_id_from_home,
    postgres_pool::{FenceCapture, Pool, Transaction, TransactionError},
};
use serde_json::json;
use tokio::time::{Instant, timeout_at};
use tokio_postgres::error::SqlState;
use uuid::Uuid;

use crate::{
    deletion::{
        self, CLEANUP_TASK_CLOSED, Finalization, Kind, Outcome, RemovalIdentity, WriteError,
    },
    effects::{
        LocalRemovalSurface, LocalRemoveOutcome, LocalWorkspaceRemove, MachineEffects,
        PreparedLocalRemoval,
    },
    runs::RunReadError,
};

const LOCAL_EXPIRY_LIMIT: i64 = 50;
const REGISTRY_SCAN_LIMIT: i64 = 1_000;
// Durable deleting worktree rows belong to startup recovery, even if Git already removed the path.
const MISSING_WORKTREE_STATUS: &str = "AND w.status IS DISTINCT FROM 'deleting'";
type ExpiryCursor = (DateTime<Utc>, Uuid);

/// One operation in the hourly isolation pass, in worker order.
#[derive(Clone, Copy)]
pub enum Step {
    /// Remove expired worktrees owned by the local machine.
    ExpiredWorktrees,
    /// Count expired local clones pending a shared checkout admission contract.
    ExpiredClones,
    /// Retain the remote expiry slot pending receiver-side safety proofs.
    RemoteExpiry,
    /// Remove registrations whose local filesystem paths are absent.
    MissingRecords,
    /// Register existing managed checkouts for known local projects.
    Reconcile,
}

pub(crate) struct Candidate {
    pub(super) kind: Kind,
    pub(super) id: Uuid,
    pub(super) project: Uuid,
    pub(super) machine: Uuid,
    path: String,
    source: Option<String>,
    pub(super) version: String,
    cleanup_after: Option<DateTime<Utc>>,
}

impl Candidate {
    fn identity(&self) -> RemovalIdentity<'_> {
        RemovalIdentity {
            kind: self.kind,
            id: self.id,
            project: self.project,
            machine: self.machine,
            path: &self.path,
        }
    }
}

#[derive(Clone, Copy)]
enum Selection {
    LocalExpiry,
    Missing,
}

enum Expected {
    Expired,
    Missing,
}

/// Run one step under the caller's captured lease. A candidate refusal does not end the pass.
pub async fn run(
    ctx: &FamilyContext,
    step: Step,
    stopped: impl Fn() -> bool + Sync,
) -> Result<u64> {
    let pool = ctx
        .serve_pool()
        .context("isolation maintenance needs a serve pool")?;
    let machine = read_machine_id_from_home(ctx.home())?.parse()?;
    let mut count = 0;
    match step {
        Step::ExpiredWorktrees => {
            count = expire(ctx, &pool, machine, &stopped).await?;
        }
        Step::ExpiredClones => {
            let rows = candidates(
                &pool,
                machine,
                Kind::Clone,
                Selection::LocalExpiry,
                LOCAL_EXPIRY_LIMIT,
                None,
            )
            .await?;
            count = u64::try_from(rows.len())?;
        }
        // The node removal contract has no unattended safety intent. Keep the slot
        // inert until the receiving side can prove it preserves local files and refs.
        Step::RemoteExpiry => (),
        Step::MissingRecords => {
            let worktrees = candidates(
                &pool,
                machine,
                Kind::Worktree,
                Selection::Missing,
                REGISTRY_SCAN_LIMIT,
                None,
            )
            .await?;
            let clones = candidates(
                &pool,
                machine,
                Kind::Clone,
                Selection::Missing,
                REGISTRY_SCAN_LIMIT,
                None,
            )
            .await?;
            let effects = ctx
                .extension::<Arc<dyn MachineEffects>>()
                .context("missing checkout cleanup needs machine effects")?;
            for candidate in worktrees.into_iter().chain(clones) {
                if stopped() {
                    return Ok(count);
                }
                if provably_absent(Path::new(&candidate.path)).await {
                    match purge_missing(&**effects, &pool, &candidate).await {
                        Ok(removed) => count += u64::from(removed),
                        Err(WriteError(_, Some(kind))) if !FenceCapture::current_refused() => {
                            tracing::warn!(checkout_id = %candidate.id, error_kind = kind, "Missing checkout cleanup failed");
                        }
                        Err(WriteError(error, _)) => return Err(error.into()),
                    }
                }
            }
        }
        Step::Reconcile => return reconciliation::run(ctx, &pool, machine, &stopped).await,
    }
    Ok(count)
}

async fn candidates(
    pool: &Pool,
    machine: Uuid,
    kind: Kind,
    selection: Selection,
    limit: i64,
    after: Option<ExpiryCursor>,
) -> Result<Vec<Candidate>> {
    let table = kind.table();
    let path = kind.path_column();
    let (predicate, order) = match selection {
        Selection::Missing => match kind {
            Kind::Worktree => (
                MISSING_WORKTREE_STATUS.to_owned(),
                "w.created_at DESC, w.id",
            ),
            Kind::Clone => (
                String::new(),
                "(w.status='cleanup') DESC, w.created_at DESC, w.id",
            ),
        },
        Selection::LocalExpiry => (
            format!(
                "AND w.status='merged' AND w.agent_session_id IS NULL
                 AND w.cleanup_after < now() AND {CLEANUP_TASK_CLOSED}"
            ),
            // Process the oldest expiry first, even when it is waiting for a row lock.
            "w.cleanup_after, w.id",
        ),
    };
    let conn = pool.get().await?;
    let after_date = after.map(|(when, _)| when);
    let after_id = after.map(|(_, id)| id);
    let rows = conn
        .query(
            &format!(
                "SELECT w.id, w.project_id, w.machine_id, w.{path}, pc.root_path, w.xmin::text,
                        w.cleanup_after
                 FROM {table} w LEFT JOIN project_checkouts pc
                      ON pc.project_id=w.project_id AND pc.machine_id=w.machine_id
                 WHERE w.machine_id=$1 {predicate}
                   AND ($3::timestamptz IS NULL OR (w.cleanup_after, w.id) > ($3, $4::uuid))
                 ORDER BY {order} LIMIT $2"
            ),
            &[&machine, &limit, &after_date, &after_id],
        )
        .await?;
    rows.iter()
        .map(|row| {
            Ok(Candidate {
                kind,
                id: row.try_get(0)?,
                project: row.try_get(1)?,
                machine: row.try_get(2)?,
                path: row.try_get(3)?,
                source: row.try_get(4)?,
                version: row.try_get(5)?,
                cleanup_after: row.try_get(6)?,
            })
        })
        .collect()
}

async fn expire(
    ctx: &FamilyContext,
    pool: &Pool,
    machine: Uuid,
    stopped: &impl Fn() -> bool,
) -> Result<u64> {
    let effects = ctx
        .extension::<Arc<dyn MachineEffects>>()
        .context("expiry needs machine effects for target cleanup")?;
    let mut count = 0;
    let mut examined = 0;
    let mut after = None;
    let mut seen = HashSet::new();
    while examined < REGISTRY_SCAN_LIMIT && !stopped() {
        let limit = LOCAL_EXPIRY_LIMIT.min(REGISTRY_SCAN_LIMIT - examined);
        let rows = candidates(
            pool,
            machine,
            Kind::Worktree,
            Selection::LocalExpiry,
            limit,
            after,
        )
        .await?;
        let full_page = i64::try_from(rows.len())? == limit;
        for candidate in rows {
            if stopped() {
                return Ok(u64::try_from(count)?);
            }
            examined += 1;
            after = Some((
                candidate
                    .cleanup_after
                    .context("missing expiry timestamp")?,
                candidate.id,
            ));
            if !seen.insert(candidate.id) {
                continue;
            }
            match deletion::remove_hourly(ctx, &candidate).await {
                Ok(Outcome::Removed { .. }) => {
                    count += 1;
                    if let Some(_guard) = effects
                        .local_checkout_removal_guard(PathBuf::from(&candidate.path))
                        .await
                    {
                        cleanup_absent_targets(&**effects, &candidate).await;
                    } else {
                        tracing::warn!(checkout_id = %candidate.id, error_kind = "path_guard", "Could not clean targets for expired checkout");
                    }
                    if count == LOCAL_EXPIRY_LIMIT {
                        return Ok(u64::try_from(count)?);
                    }
                }
                Ok(Outcome::Missing | Outcome::Refused(_)) => (),
                Ok(Outcome::Incomplete(_)) => {
                    tracing::warn!(checkout_id = %candidate.id, "Hourly checkout removal is incomplete");
                }
                Err(WriteError(_, Some(kind))) if !FenceCapture::current_refused() => {
                    tracing::warn!(checkout_id = %candidate.id, error_kind = kind, "Hourly checkout removal failed");
                }
                Err(WriteError(error, _)) => return Err(error.into()),
            }
        }
        if !full_page {
            break;
        }
    }
    Ok(u64::try_from(count)?)
}

pub(crate) fn row_failure(error: &TransactionError) -> Option<&'static str> {
    match error {
        TransactionError::Row(_) => Some("row"),
        TransactionError::Server(error) => {
            let code = error.code()?.code();
            if code.starts_with("23") {
                Some("constraint")
            } else if code.starts_with("22") {
                Some("data")
            } else if matches!(code, "55P03" | "40P01") {
                Some("contention")
            } else {
                None
            }
        }
        _ => None,
    }
}

impl WriteError {
    /// A cancelled candidate statement can be retried on the next pass.
    pub(crate) fn row_statement(error: TransactionError) -> Self {
        if matches!(&error, TransactionError::Server(server)
            if server.code() == Some(&SqlState::QUERY_CANCELED))
        {
            Self(DomainError::internal(error), Some("timeout"))
        } else {
            error.into()
        }
    }
}

pub(crate) async fn expiry_candidate_is_current(
    pool: &Pool,
    tx: &Transaction<'_>,
    candidate: &Candidate,
) -> Result<bool, WriteError> {
    let deadline = Instant::now() + Duration::from_secs(20);
    let current = timeout_at(
        deadline,
        last_candidate_recheck(tx, candidate, Expected::Expired),
    )
    .await
    .map_err(|error| WriteError(DomainError::internal(error), Some("timeout")))??;
    if current {
        timeout_at(deadline, tx.check_external_authority(pool))
            .await
            .map_err(|_| TransactionError::DeadlinePassed)??;
    }
    Ok(current)
}

/// Called after locking the candidate row and before reserving the destructive effect.
async fn last_candidate_recheck(
    tx: &Transaction<'_>,
    candidate: &Candidate,
    expected: Expected,
) -> Result<bool, WriteError> {
    let table = candidate.kind.table();
    let path = candidate.kind.path_column();
    let expiry = match expected {
        Expected::Expired => "AND w.status='merged' AND w.cleanup_after < now()",
        Expected::Missing if matches!(candidate.kind, Kind::Worktree) => MISSING_WORKTREE_STATUS,
        Expected::Missing => "",
    };
    let eligible = tx
        .query_opt(
            &format!(
                "SELECT w.task_id FROM {table} w LEFT JOIN project_checkouts pc
                      ON pc.project_id=w.project_id AND pc.machine_id=w.machine_id
                 WHERE w.id=$1 AND w.project_id=$2 AND w.machine_id=$3 AND w.{path}=$4
                   AND pc.root_path IS NOT DISTINCT FROM $5 AND w.xmin::text=$6
                   AND w.agent_session_id IS NULL {expiry}
                   AND NOT EXISTS (
                       SELECT 1 FROM sessions s WHERE s.machine_id=w.machine_id
                         AND s.status IN ('active','paused','waiting','idle','interrupted',
                                          'awaiting_input','awaiting_approval','awaiting_handoff')
                         AND (s.workspace_path=w.{path} OR starts_with(s.workspace_path,w.{path} || '/'))
                         AND (NOT EXISTS (SELECT 1 FROM agent_runs r WHERE r.child_session_id=s.id)
                              OR EXISTS (SELECT 1 FROM agent_runs r WHERE r.child_session_id=s.id
                                         AND r.status IN ('queued','pending','running')))
                   )"
            ),
            &[
                &candidate.id,
                &candidate.project,
                &candidate.machine,
                &candidate.path,
                &candidate.source,
                &candidate.version,
            ],
        )
        .await
        .map_err(WriteError::row_statement)?;
    let Some(eligible) = eligible else {
        return Ok(false);
    };
    // Do not wait on a task writer while holding a workspace row. Python also skips
    // tasks under mutation and holds closed tasks through the local removal.
    if let Some(task) = eligible.get::<_, Option<Uuid>>(0)
        && tx
            .query_opt(
                "SELECT 1 FROM tasks WHERE id=$1 AND closed_at IS NOT NULL
                 AND claimed_by_session_id IS NULL FOR SHARE SKIP LOCKED",
                &[&task],
            )
            .await
            .map_err(WriteError::row_statement)?
            .is_none()
    {
        return Ok(false);
    }

    let worktree = matches!(candidate.kind, Kind::Worktree).then_some(candidate.id);
    let rows = tx
        .query(
            "SELECT r.id, r.status IN ('queued','pending','running') AS live
             FROM agent_runs r LEFT JOIN sessions s ON s.id=r.child_session_id
             WHERE r.machine_id=$1 AND (r.worktree_id=$2 OR s.workspace_path=$3
                                        OR starts_with(s.workspace_path,$3 || '/'))
             ORDER BY r.id FOR UPDATE OF r NOWAIT",
            &[&candidate.machine, &worktree, &candidate.path],
        )
        .await
        .map_err(WriteError::row_statement)?;
    for row in rows {
        if row.get::<_, bool>(1)
            || crate::remote_stop::run_workspace_held_in(tx, row.get(0))
                .await
                .map_err(|error| match error {
                    RunReadError::Transaction(error) => WriteError::row_statement(error),
                    error => DomainError::internal(error).into(),
                })?
        {
            return Ok(false);
        }
    }
    Ok(true)
}

pub(crate) async fn finish_local_expiry(
    tx: &Transaction<'_>,
    candidate: &Candidate,
    request: LocalWorkspaceRemove,
    remove: PreparedLocalRemoval,
) -> Result<Outcome, WriteError> {
    let branch = request.branch_name.clone();
    Ok(match remove(request).await {
        LocalRemoveOutcome::Removed => {
            let artifacts = deletion::finalize_removed(
                tx,
                candidate.identity(),
                Some(&candidate.path),
                Finalization::Hourly,
            )
            .await?;
            Outcome::Removed {
                id: candidate.id,
                project: candidate.project,
                machine: candidate.machine,
                branch,
                path: candidate.path.clone(),
                artifacts,
                remote: false,
            }
        }
        LocalRemoveOutcome::Refused {
            error, error_code, ..
        } => Outcome::Refused(json!({"error": error, "error_code": error_code})),
        LocalRemoveOutcome::Incomplete {
            error, error_code, ..
        } => Outcome::Incomplete(json!({"error": error, "error_code": error_code})),
    })
}

async fn cleanup_absent_targets(effects: &dyn MachineEffects, candidate: &Candidate) -> bool {
    if !provably_absent(Path::new(&candidate.path)).await {
        return false;
    }
    let outcome = effects
        .local_workspace_remove(LocalWorkspaceRemove {
            project_id: candidate.project,
            mode: candidate.kind.mode(),
            path: PathBuf::from(&candidate.path),
            branch_name: None,
            source_root: PathBuf::new(),
            base_branch: None,
            force: false,
            force_delete_branch: false,
            merged_into: None,
            surface: LocalRemovalSurface::MissingRegistry,
            recovery: None,
        })
        .await;
    if !matches!(outcome, LocalRemoveOutcome::Removed) {
        tracing::warn!(checkout_id = %candidate.id, error_kind = "target_cleanup", "Could not clean targets for absent checkout");
        return false;
    }
    true
}

async fn purge_missing(
    effects: &dyn MachineEffects,
    pool: &Pool,
    candidate: &Candidate,
) -> Result<bool, WriteError> {
    let Some(_guard) = effects
        .local_checkout_removal_guard(PathBuf::from(&candidate.path))
        .await
    else {
        return Ok(false);
    };
    // Keep the row for retry if recursive target cleanup fails. Release database
    // locks during that cleanup and recheck the same row before committing removal.
    let eligible = pool
        .fenced_transaction_bounded(Instant::now() + Duration::from_secs(15), None, async |tx| {
            missing_candidate_is_current(pool, tx, candidate).await
        })
        .await?;
    if !eligible || !cleanup_absent_targets(effects, candidate).await {
        return Ok(false);
    }
    pool.fenced_transaction_bounded(Instant::now() + Duration::from_secs(15), None, async |tx| {
        if !missing_candidate_is_current(pool, tx, candidate).await? {
            return Ok(false);
        }
        deletion::finalize_removed(
            tx,
            candidate.identity(),
            Some(&candidate.path),
            Finalization::Hourly,
        )
        .await?;
        Ok(true)
    })
    .await
}

async fn missing_candidate_is_current(
    pool: &Pool,
    tx: &Transaction<'_>,
    candidate: &Candidate,
) -> Result<bool, WriteError> {
    let table = candidate.kind.table();
    let found = tx
        .query_opt(
            &format!("SELECT 1 FROM {table} WHERE id=$1 FOR UPDATE"),
            &[&candidate.id],
        )
        .await
        .map_err(WriteError::row_statement)?;
    if found.is_none() || !last_candidate_recheck(tx, candidate, Expected::Missing).await? {
        return Ok(false);
    }
    tx.check_external_authority(pool).await?;
    Ok(provably_absent(Path::new(&candidate.path)).await)
}

async fn provably_absent(path: &Path) -> bool {
    if !path.is_absolute()
        || path
            .components()
            .any(|c| c == std::path::Component::ParentDir)
    {
        return false;
    }
    // Check ancestry so a dangling symlink does not masquerade as an absent directory.
    for ancestor in path.ancestors() {
        match tokio::fs::symlink_metadata(ancestor).await {
            Ok(metadata) if metadata.is_dir() && !metadata.is_symlink() => {
                return ancestor != path
                    && tokio::fs::canonicalize(ancestor)
                        .await
                        .is_ok_and(|root| root == ancestor);
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            _ => return false,
        }
    }
    false
}
