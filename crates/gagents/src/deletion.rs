//! Shared checkout deletion transaction for HTTP, MCP, and recovery.

use crate::checkout_gate::Principal;
use crate::effects::{
    LocalCheckoutInspection, LocalRemovalSurface, LocalRemoveOutcome, LocalWorkspaceRemove,
    MachineEffects, WorkspaceMode, WorkspaceRemove,
};
use crate::hourly_isolation::{self, Candidate};
use gobby_core::{
    admission::Caller,
    checkout_admission,
    deployment::{resolve_links, resolve_user_path},
    domain_error::{DomainError, DomainErrorClass},
    family::FamilyContext,
    machine::read_machine_id_from_home,
    postgres_pool::{Pool, Transaction, TransactionError},
    project_metadata,
};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::time::Instant;
use uuid::Uuid;

mod local;
mod remote;
pub(crate) use local::try_key as try_admission_key;
pub use local::{HookCheckoutRemoval, remove_hook_checkout};

#[derive(Clone, Copy)]
pub(crate) enum Kind {
    Worktree,
    Clone,
}
impl Kind {
    #[cfg(unix)]
    fn admission_kind(self) -> gobby_core::checkout_admission::Kind {
        match self {
            Self::Worktree => gobby_core::checkout_admission::Kind::Worktree,
            Self::Clone => gobby_core::checkout_admission::Kind::Clone,
        }
    }

    pub(crate) fn table(self) -> &'static str {
        match self {
            Self::Worktree => "worktrees",
            Self::Clone => "clones",
        }
    }
    pub(crate) fn path_column(self) -> &'static str {
        match self {
            Self::Worktree => "worktree_path",
            Self::Clone => "clone_path",
        }
    }
    pub(crate) fn mode(self) -> WorkspaceMode {
        match self {
            Self::Worktree => WorkspaceMode::Worktree,
            Self::Clone => WorkspaceMode::Clone,
        }
    }
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Worktree => "worktree",
            Self::Clone => "clone",
        }
    }
}

#[derive(Default)]
pub(crate) struct Options {
    pub force: bool,
    pub force_delete_branch: bool,
    pub merged_into: Option<String>,
}

pub(crate) const CLEANUP_TASK_CLOSED: &str = "(w.task_id IS NULL OR EXISTS (
    SELECT 1 FROM tasks t WHERE t.id=w.task_id
    AND t.closed_at IS NOT NULL AND t.claimed_by_session_id IS NULL
))";

#[derive(Clone, Copy)]
pub(crate) enum Cleanup<'a> {
    StaleWorktree(&'a str),
    ExpiredWorktree(&'a str),
    StaleClone(&'a str),
    Hourly(&'a Candidate),
}

impl Cleanup<'_> {
    fn eligible(self, status: &str, version: &str) -> bool {
        let (expected, selected) = match self {
            Self::StaleWorktree(version) => ("abandoned", version),
            Self::ExpiredWorktree(version) => ("merged", version),
            Self::StaleClone(version) => ("stale", version),
            Self::Hourly(candidate) => ("merged", candidate.version.as_str()),
        };
        status == expected && version == selected
    }
}

pub(crate) enum Outcome {
    Missing,
    Removed {
        id: Uuid,
        project: Uuid,
        machine: Uuid,
        branch: Option<String>,
        path: String,
        artifacts: u64,
        remote: bool,
    },
    Refused(Value),
    Incomplete(Value),
}

fn unavailable(message: &str) -> DomainError {
    DomainError::new(DomainErrorClass::Unavailable, message)
}
fn forbidden() -> DomainError {
    DomainError::new(DomainErrorClass::Forbidden, "checkout authority refused")
}
fn require_status(status: Option<String>) -> Result<String, DomainError> {
    status.ok_or_else(|| {
        DomainError::new(DomainErrorClass::Conflict, "Checkout record has no status")
    })
}
fn refusal(code: &str) -> Value {
    json!({"success": false, "error_code": code})
}

pub(crate) fn authorized(principal: &Principal, project: Uuid, owner: Option<Uuid>) -> bool {
    let caller = match principal {
        Principal::Route(caller) => caller,
        Principal::Owner(user) => return owner == Some(*user),
        Principal::Unbound => return true,
    };
    match caller {
        Caller::BreakGlass => true,
        Caller::ApiKey { user_id, .. } | Caller::Browser { user_id } => {
            user_id.parse::<Uuid>().ok() == owner && owner.is_some()
        }
        Caller::BrowserConfined(scope) => {
            scope.project_id == project.to_string()
                && scope.user_id.parse::<Uuid>().ok() == owner
                && owner.is_some()
        }
        _ => false,
    }
}

pub(crate) async fn delete(
    ctx: &FamilyContext,
    kind: Kind,
    id: Uuid,
    project: Option<Uuid>,
    caller: Option<&Principal>,
    options: Options,
    surface: LocalRemovalSurface,
) -> Result<Outcome, DomainError> {
    remove(ctx, (kind, id), project, caller, options, surface, None)
        .await
        .map_err(|error| error.0)
}

pub(crate) async fn remove_cleanup(
    ctx: &FamilyContext,
    id: Uuid,
    project: Uuid,
    caller: &Principal,
    options: Options,
    cleanup: Cleanup<'_>,
) -> Result<Outcome, DomainError> {
    let kind = match cleanup {
        Cleanup::StaleWorktree(_) | Cleanup::ExpiredWorktree(_) => Kind::Worktree,
        Cleanup::StaleClone(_) => Kind::Clone,
        Cleanup::Hourly(candidate) => candidate.kind,
    };
    remove(
        ctx,
        (kind, id),
        Some(project),
        Some(caller),
        options,
        LocalRemovalSurface::Mcp,
        Some(cleanup),
    )
    .await
    .map_err(|error| error.0)
}

pub(crate) async fn remove_hourly(
    ctx: &FamilyContext,
    candidate: &Candidate,
) -> Result<Outcome, WriteError> {
    remove(
        ctx,
        (candidate.kind, candidate.id),
        Some(candidate.project),
        None,
        Options::default(),
        LocalRemovalSurface::HourlyExpiry,
        Some(Cleanup::Hourly(candidate)),
    )
    .await
}

/// Keep domain refusals distinct from storage errors across the transaction boundary.
pub(crate) struct WriteError(pub(crate) DomainError, pub(crate) Option<&'static str>);

impl From<TransactionError> for WriteError {
    fn from(error: TransactionError) -> Self {
        let row_failure = hourly_isolation::row_failure(&error);
        Self(DomainError::internal(error), row_failure)
    }
}

impl From<DomainError> for WriteError {
    fn from(error: DomainError) -> Self {
        Self(error, None)
    }
}

struct Reservation {
    row_project: Uuid,
    machine: Uuid,
    branch: Option<String>,
    path: String,
    base: Option<String>,
    source: String,
    prior: String,
    version: String,
    #[cfg(unix)]
    receipt: Option<gobby_core::checkout_admission::removal::Receipt>,
}

pub(crate) struct RemovalIdentity<'a> {
    pub kind: Kind,
    pub id: Uuid,
    pub project: Uuid,
    pub machine: Uuid,
    pub path: &'a str,
}

/// Finalize a removal while the caller holds the matching checkout row lock.
pub(crate) async fn finalize_removed(
    tx: &Transaction<'_>,
    checkout: RemovalIdentity<'_>,
    index_root: Option<&str>,
) -> Result<u64, WriteError> {
    let RemovalIdentity {
        kind,
        id,
        project,
        machine,
        path,
    } = checkout;
    if let Some(root) = index_root.filter(|_| matches!(kind, Kind::Worktree)) {
        let overlay: Uuid = gobby_core::project::code_index_id_for_canonical_root(Path::new(root))
            .parse()
            .map_err(DomainError::internal)?;
        tx.execute(
            "DELETE FROM code_indexed_project_states s
             WHERE s.machine_id=$1 AND s.project_id=$2 AND s.root_path=$3 AND s.project_id<>$4
             AND NOT EXISTS (SELECT 1 FROM projects p WHERE p.id=s.project_id)",
            &[&machine, &overlay, &root, &project],
        )
        .await
        .map_err(WriteError::row_statement)?;
    }
    let artifact = format!("{}_id", kind.name());
    let column = kind.path_column();
    let artifacts = tx
        .execute(
            &format!(
                "UPDATE task_artifacts SET {artifact}=NULL, {column}=NULL WHERE {artifact}=$1"
            ),
            &[&id],
        )
        .await
        .map_err(WriteError::row_statement)?;
    tx.execute(
        "UPDATE sessions SET workspace_path=NULL, workspace_generation=workspace_generation+1
         WHERE project_id=$1 AND machine_id=$2 AND workspace_path=$3",
        &[&project, &machine, &path],
    )
    .await
    .map_err(WriteError::row_statement)?;
    tx.execute(&format!("DELETE FROM {} WHERE id=$1", kind.table()), &[&id])
        .await
        .map_err(WriteError::row_statement)?;
    Ok(artifacts)
}

async fn remove(
    ctx: &FamilyContext,
    target: (Kind, Uuid),
    project: Option<Uuid>,
    caller: Option<&Principal>,
    options: Options,
    surface: LocalRemovalSurface,
    cleanup: Option<Cleanup<'_>>,
) -> Result<Outcome, WriteError> {
    let pool = ctx
        .serve_pool()
        .ok_or_else(|| unavailable("hub unavailable"))?;
    let effects = ctx
        .extension::<Arc<dyn MachineEffects>>()
        .ok_or_else(|| unavailable("checkout effects unavailable"))?;
    let local = read_machine_id_from_home(ctx.home())
        .ok()
        .and_then(|id| id.parse::<Uuid>().ok())
        .ok_or_else(|| unavailable("machine identity unavailable"))?;
    remove_with_services(
        RemovalServices {
            pool: &pool,
            effects: &**effects,
            home: ctx.home(),
            local,
            hook: None,
        },
        target,
        project,
        caller,
        options,
        surface,
        cleanup,
    )
    .await
}

struct RemovalServices<'a> {
    pool: &'a Pool,
    effects: &'a dyn MachineEffects,
    home: &'a Path,
    local: Uuid,
    hook: Option<HookCheckoutRemoval<'a>>,
}

async fn remove_with_services(
    services: RemovalServices<'_>,
    target: (Kind, Uuid),
    project: Option<Uuid>,
    caller: Option<&Principal>,
    options: Options,
    surface: LocalRemovalSurface,
    cleanup: Option<Cleanup<'_>>,
) -> Result<Outcome, WriteError> {
    let RemovalServices {
        pool,
        effects,
        home,
        local,
        hook,
    } = services;
    let (kind, id) = target;
    let hourly = cleanup.and_then(|cleanup| match cleanup {
        Cleanup::Hourly(candidate) => Some(candidate),
        _ => None,
    });
    let cleanup = cleanup.filter(|cleanup| !matches!(cleanup, Cleanup::Hourly(_)));
    let recovery = matches!(
        surface,
        LocalRemovalSurface::Recovery | LocalRemovalSurface::RecoverMissing
    );
    let table = kind.table();
    let path_column = kind.path_column();
    let Some(selected) = local::select(pool, kind, id).await? else {
        return Ok(Outcome::Missing);
    };
    if project.is_some_and(|project| project != selected.project)
        || caller.is_some_and(|caller| !authorized(caller, selected.project, selected.owner))
    {
        return Err(forbidden().into());
    }
    if hook.as_ref().is_some_and(|hook| {
        selected.machine != hook.machine
            || Path::new(&selected.path) != hook.path
            || selected.source.as_deref().map(Path::new) != Some(hook.source)
    }) {
        return Err(forbidden().into());
    }
    let leaving_session = hook.and_then(|hook| hook.leaving_session);
    let capture = pool.effective_capture();
    if selected.machine == local {
        local::require_current(pool, &capture)?;
    }
    #[cfg(unix)]
    let witness = if selected.machine == local && !recovery {
        let Some(witness) = local::witness(kind, &selected, &options).await else {
            return Ok(Outcome::Refused(refusal("checkout_unresolved")));
        };
        Some(witness)
    } else {
        None
    };
    let retained_removal = if matches!(cleanup, Some(Cleanup::StaleWorktree(_))) {
        Some(
            effects
                .prepare_local_workspace_removal()
                .await
                .ok_or_else(|| unavailable("retained checkout removal unavailable"))?,
        )
    } else {
        None
    };
    let retain = retained_removal.is_some();
    let hourly_local_removal = if hourly.is_some_and(|candidate| candidate.machine == local) {
        Some(
            effects
                .prepare_local_workspace_removal()
                .await
                .ok_or_else(|| unavailable("hourly checkout removal unavailable"))?,
        )
    } else {
        None
    };
    let reserve =
        {
            async |tx: &Transaction<'_>| -> Result<_, WriteError> {
                if selected.machine == local {
                    local::require_current(pool, &capture)?;
                    if !local::try_key(tx, selected.machine, &selected.path).await? {
                        return Ok(Err(Outcome::Refused(refusal("checkout_busy"))));
                    }
                }
                if hourly.is_some() {
                    tx.query_one(
                        "SELECT set_config('lock_timeout', '5s', true),
                            set_config('statement_timeout', '10s', true)",
                        &[],
                    )
                    .await?;
                }
                let expiry = if matches!(cleanup, Some(Cleanup::ExpiredWorktree(_))) {
                    format!(" AND w.cleanup_after < now() AND {CLEANUP_TASK_CLOSED}")
                } else {
                    String::new()
                };
                let row = tx
                    .query_opt(
                        &format!(
                            "SELECT w.project_id, w.machine_id, w.branch_name, w.{path_column},
                                w.base_branch, w.status, m.owner_user_id, pc.root_path,
                                w.agent_session_id, w.xmin::text
                         FROM {table} w JOIN machines m ON m.id=w.machine_id
                         LEFT JOIN project_checkouts pc
                           ON pc.project_id=w.project_id AND pc.machine_id=w.machine_id
                         WHERE w.id=$1{expiry} FOR UPDATE OF w"
                        ),
                        &[&id],
                    )
                    .await
                    .map_err(WriteError::row_statement)?;
                let Some(row) = row else {
                    return Ok(Err(Outcome::Missing));
                };
                let row_project: Uuid = row.get(0);
                let machine: Uuid = row.get(1);
                let branch: Option<String> = row.get(2);
                let path: String = row.get(3);
                let base: Option<String> = row.get(4);
                let owner: Option<Uuid> = row.get(6);
                let source: Option<String> = row.get(7);
                if machine != selected.machine
                    || row_project != selected.project
                    || path != selected.path
                    || source != selected.source
                    || row.get::<_, String>(9) != selected.version
                {
                    return Ok(Err(Outcome::Refused(refusal("checkout_cleanup_changed"))));
                }
                if project.is_some_and(|p| p != row_project)
                    || caller.is_some_and(|c| !authorized(c, row_project, owner))
                {
                    return Err(forbidden().into());
                }
                let prior = require_status(row.get(5))?;
                if let Some(session) = leaving_session
                && tx.query_opt(
                    "SELECT 1 FROM sessions WHERE id=$1 AND machine_id=$2 AND project_id=$3",
                    &[&session, &machine, &row_project],
                ).await?.is_none()
            {
                return Err(forbidden().into());
            }
                if recovery && (machine != local || prior != "deleting") {
                    return Ok(Err(Outcome::Refused(refusal(
                        "worktree_removal_in_progress",
                    ))));
                }
                if !recovery && prior == "deleting" {
                    return Ok(Err(Outcome::Refused(refusal(
                        "worktree_removal_in_progress",
                    ))));
                }
                let remote = machine != local;
                if remote
                    && matches!(kind, Kind::Worktree)
                    && crate::remote_stop::workspace_held_in(tx, id, machine)
                        .await
                        .map_err(|_| unavailable("remote workspace hold unavailable"))?
                {
                    return Ok(Err(Outcome::Refused(refusal("remote_workspace_held"))));
                }
                if let Some(cleanup) = cleanup
                    && (remote
                        || row.get::<_, Option<Uuid>>(8).is_some()
                        || !cleanup.eligible(&prior, row.get(9)))
                {
                    return Ok(Err(Outcome::Refused(refusal("checkout_cleanup_changed"))));
                }
                if remote && branch.is_none() {
                    return Ok(Err(Outcome::Refused(refusal("branch_required"))));
                }
                if !remote
                    && checkout_admission::occupied_except(
                        tx,
                        machine,
                        matches!(kind, Kind::Worktree).then_some(id),
                        row.get(8),
                        &path,
                        leaving_session,
                    )
                    .await?
                {
                    return Ok(Err(Outcome::Refused(
                        json!({"success":false,"error_code":"worktree_in_use",
                "error":"Live session is working in the checkout; it was not deleted"}),
                    )));
                }

                let Some(source) = source else {
                    return Ok(Err(Outcome::Refused(refusal("checkout_unresolved"))));
                };
                if let Some(candidate) = hourly
                    && (remote
                        || !hourly_isolation::expiry_candidate_is_current(pool, tx, candidate)
                            .await?)
                {
                    return Ok(Err(Outcome::Refused(refusal("checkout_cleanup_changed"))));
                }
                let version = if recovery {
                    selected.version.clone()
                } else {
                    tx.query_one(
                        &format!(
                            "UPDATE {table} SET status='deleting', updated_at=now() \
                      WHERE id=$1 RETURNING xmin::text"
                        ),
                        &[&id],
                    )
                    .await?
                    .get(0)
                };
                #[cfg(unix)]
                let receipt = if let Some(witness) = witness {
                    let epoch = capture
                        .captured_epoch()
                        .ok_or_else(|| unavailable("checkout lease unavailable"))?;
                    let reservation = gobby_core::checkout_admission::removal::Reservation {
                        machine,
                        project: row_project,
                        row: id,
                        version: version.clone(),
                        kind: kind.admission_kind(),
                        path: PathBuf::from(&path),
                        source: PathBuf::from(&source),
                    };
                    Some(local::save(home, reservation, epoch, witness).await?)
                } else {
                    None
                };
                Ok(Ok(Reservation {
                    row_project,
                    machine,
                    branch,
                    path,
                    base,
                    source,
                    prior,
                    version,
                    #[cfg(unix)]
                    receipt,
                }))
            }
        };
    let reserved = if hourly.is_some() {
        // This transaction reserves. The separate Git effect cannot hold its row locks.
        pool.fenced_transaction_until(Instant::now() + Duration::from_secs(10), None, reserve)
            .await?
    } else {
        pool.transaction(None, reserve).await?
    };
    let Reservation {
        row_project,
        machine,
        branch,
        path,
        base,
        source,
        prior,
        version: reservation,
        #[cfg(unix)]
        receipt,
    } = match reserved {
        Ok(reservation) => reservation,
        Err(outcome) => return Ok(outcome),
    };
    let remote = machine != local;
    let local_request = || LocalWorkspaceRemove {
        project_id: row_project,
        mode: kind.mode(),
        path: PathBuf::from(&path),
        branch_name: branch.clone(),
        source_root: PathBuf::from(&source),
        base_branch: base.clone(),
        force: options.force,
        force_delete_branch: options.force_delete_branch,
        merged_into: options.merged_into.clone(),
        surface,
        leaving_session,
        #[cfg(unix)]
        admission: Some(gobby_core::checkout_admission::removal::Reservation {
            machine,
            project: row_project,
            row: id,
            version: reservation.clone(),
            kind: kind.admission_kind(),
            path: PathBuf::from(&path),
            source: PathBuf::from(&source),
        }),
    };
    #[cfg(unix)]
    let receipt = if recovery && !remote {
        match local_request().admission {
            Some(reservation) => local::load_receipt(home, reservation).await,
            None => None,
        }
    } else {
        receipt
    };
    let index_root = local::index_root(kind, id, Path::new(&path), remote, recovery).await;
    let result = if remote {
        let request = WorkspaceRemove {
            project_id: row_project.to_string(),
            mode: kind.mode(),
            path: path.clone(),
            branch_name: branch.clone().unwrap_or_default(),
            source_root: source,
            force: options.force,
            force_delete_branch: options.force_delete_branch,
            merged_into: options.merged_into,
        };
        remote::remove(effects, machine, request).await
    } else {
        local::require_current(pool, &capture)?;
        let removal = capture
            .clone()
            .scope(async {
                match hourly_local_removal.or(retained_removal) {
                    Some(remove) => remove(local_request()).await,
                    None => effects.local_workspace_remove(local_request()).await,
                }
            })
            .await;
        local::require_current(pool, &capture)?;
        local::outcome(kind, removal)
    };
    let local_path = (!remote).then_some((machine, path.as_str()));
    if let Some(outcome) = result {
        if matches!(outcome, Outcome::Refused(_)) && !recovery {
            local::restore_prior_status(pool, table, id, &prior, &reservation, local_path).await?;
        }
        return Ok(outcome);
    }
    let outcome = pool.transaction(None, async |tx| -> Result<_, WriteError> {
        if !remote {
            local::require_current(pool, &capture)?;
            if !local::try_key(tx, machine, &path).await? {
                return Err(unavailable("checkout reservation is busy").into());
            }
        }
        // Another writer can replace the deleting reservation while removal runs.
        let reserved_row = tx
            .query_opt(
                &format!(
                    "SELECT 1 FROM {table} WHERE id=$1 AND status='deleting' \
                      AND xmin::text=$2 AND project_id=$3 AND machine_id=$4 \
                      AND {path_column}=$5 FOR UPDATE"
                ),
                &[&id, &reservation, &row_project, &machine, &path],
            )
            .await?;
        if reserved_row.is_none() {
            return Ok(Outcome::Incomplete(json!({
                "success": false,
                "error_code": "worktree_removal_incomplete",
                "error": "Checkout removal could not be finalized because its reservation changed",
            })));
        }
        let checkout = RemovalIdentity {
            kind,
            id,
            project: row_project,
            machine,
            path: &path,
        };
        let artifacts = if retain {
            tx.execute(
                &format!("UPDATE {table} SET status=$2, updated_at=now() WHERE id=$1"),
                &[&id, &prior],
            ).await?;
            0
        } else {
            finalize_removed(tx, checkout, index_root.as_deref().and_then(Path::to_str)).await?
        };
        Ok(Outcome::Removed {
            id,
            project: row_project,
            machine,
            branch,
            path,
            artifacts,
            remote,
        })
    })
    .await?;
    #[cfg(unix)]
    if matches!(outcome, Outcome::Removed { .. })
        && let Some(receipt) = receipt
    {
        local::remove_receipt(home, receipt).await;
    }
    Ok(outcome)
}

pub(crate) async fn resolve_reference(
    ctx: &FamilyContext,
    kind: Kind,
    project: Uuid,
    caller: &Principal,
    id: Option<&str>,
    path: Option<&str>,
    project_path: Option<&str>,
) -> Result<Result<Uuid, String>, DomainError> {
    let pool = ctx
        .serve_pool()
        .ok_or_else(|| unavailable("hub unavailable"))?;
    if let Some(path) = path {
        return adopt_path(ctx, &pool, kind, project, caller, path, project_path).await;
    }
    let reference = id.unwrap_or_default().trim();
    if let Ok(id) = reference.parse::<Uuid>() {
        return Ok(Ok(id));
    }
    if matches!(kind, Kind::Clone) {
        return Ok(Err(format!("Clone not found: {reference}")));
    }
    if reference.is_empty()
        || !reference
            .bytes()
            .all(|b| b.is_ascii_hexdigit() || b == b'-')
    {
        return Ok(Err(format!("Worktree '{reference}' not found")));
    }
    let conn = pool.get().await.map_err(DomainError::internal)?;
    let rows = conn.query("SELECT id FROM worktrees WHERE project_id=$1 AND left(id::text,length($2))=$2 ORDER BY id LIMIT 2", &[&project, &reference]).await.map_err(DomainError::internal)?;
    Ok(match rows.as_slice() {
        [row] => Ok(row.get(0)),
        [first, second] => Err(format!(
            "Ambiguous worktree reference '{reference}' matches: {}, {}. Pass the full worktree UUID to disambiguate.",
            first.get::<_, Uuid>(0),
            second.get::<_, Uuid>(0)
        )),
        _ => Err(format!("Worktree '{reference}' not found")),
    })
}

fn project_mismatch(kind: Kind, path: &str) -> String {
    let label = match kind {
        Kind::Worktree => "Worktree",
        Kind::Clone => "Clone",
    };
    format!("{label} path belongs to another project: {path}")
}

fn validate_adoption_project_path(
    project: Uuid,
    project_path: &str,
    source_root: &Path,
) -> Result<Option<String>, DomainError> {
    let requested = Path::new(project_path);
    if !requested.exists() {
        return Ok(Some(format!("Project path does not exist: {project_path}")));
    }
    let canonical = resolve_links(requested).map_err(|_| forbidden())?;
    if resolve_links(source_root).ok().as_ref() != Some(&canonical) {
        return Err(forbidden());
    }
    // A marker confirms the authorized registered root; it cannot select a new project.
    let marker_id = project_metadata::read(&canonical, project_metadata::MAX_LOCK_WAIT)
        .ok()
        .flatten()
        .and_then(|marker| marker.get("id")?.as_str()?.trim().parse::<Uuid>().ok());
    match marker_id {
        Some(id) if id == project => Ok(None),
        Some(_) => Err(forbidden()),
        None => Ok(Some(format!(
            "No .gobby/project.json found in {project_path}"
        ))),
    }
}

async fn adopt_path(
    ctx: &FamilyContext,
    pool: &Pool,
    kind: Kind,
    project: Uuid,
    caller: &Principal,
    path: &str,
    project_path: Option<&str>,
) -> Result<Result<Uuid, String>, DomainError> {
    let local = read_machine_id_from_home(ctx.home())
        .ok()
        .and_then(|id| id.parse::<Uuid>().ok())
        .ok_or_else(|| unavailable("machine identity unavailable"))?;
    let conn = pool.get().await.map_err(DomainError::internal)?;
    let context = conn.query_opt(
        "SELECT m.owner_user_id, p.name, pc.root_path FROM machines m LEFT JOIN project_checkouts pc ON pc.machine_id=m.id AND pc.project_id=$1 LEFT JOIN projects p ON p.id=pc.project_id WHERE m.id=$2",
        &[&project, &local],
    ).await.map_err(DomainError::internal)?;
    let owner = context.as_ref().and_then(|row| row.get(0));
    if !authorized(caller, project, owner) {
        return Err(forbidden());
    }
    let Some(context) = context else {
        return Ok(Err("Unable to resolve project context".into()));
    };
    let (Some(project_name), Some(source_root)) = (
        context.get::<_, Option<String>>(1),
        context.get::<_, Option<String>>(2),
    ) else {
        return Ok(Err("Unable to resolve project context".into()));
    };
    drop(conn);
    let source_root = PathBuf::from(source_root);
    if let Kind::Worktree = kind
        && let Some(project_path) = project_path.filter(|path| !path.is_empty())
    {
        let project_path = project_path.to_owned();
        let root = source_root.clone();
        let refused = tokio::task::spawn_blocking(move || {
            validate_adoption_project_path(project, &project_path, &root)
        })
        .await
        .map_err(DomainError::internal)??;
        if let Some(error) = refused {
            return Ok(Err(error));
        }
    }

    // Clone lookup uses the resolved spelling even if the checkout is already gone.
    let lookup_path = match kind {
        Kind::Worktree => Some(path.to_owned()),
        Kind::Clone => {
            let supplied = PathBuf::from(path);
            tokio::task::spawn_blocking(move || {
                resolve_links(&resolve_user_path(&supplied))
                    .ok()
                    .and_then(|path| path.into_os_string().into_string().ok())
            })
            .await
            .map_err(DomainError::internal)?
        }
    };
    let table = kind.table();
    let column = kind.path_column();
    let query =
        format!("SELECT id, project_id, status FROM {table} WHERE machine_id=$1 AND {column}=$2");
    if let Some(lookup_path) = lookup_path {
        let conn = pool.get().await.map_err(DomainError::internal)?;
        if let Some(row) = conn
            .query_opt(&query, &[&local, &lookup_path])
            .await
            .map_err(DomainError::internal)?
        {
            if row.get::<_, Uuid>(1) != project {
                return Ok(Err(project_mismatch(kind, &lookup_path)));
            }
            let status = require_status(row.get(2))?;
            if matches!(kind, Kind::Clone) && status != "cleanup" {
                return Ok(Ok(row.get(0)));
            }
        }
    }
    let request = LocalCheckoutInspection {
        project_id: project,
        project_name,
        mode: kind.mode(),
        path: PathBuf::from(path),
        source_root,
    };
    let effects = ctx
        .extension::<Arc<dyn MachineEffects>>()
        .ok_or_else(|| unavailable("checkout effects unavailable"))?;
    let inspected = match effects.local_checkout_inspect(request).await {
        Ok(inspected) => inspected,
        Err(error) => return Ok(Err(error)),
    };
    let Some(canonical) = inspected.path.to_str() else {
        return Ok(Err("Invalid checkout path".into()));
    };
    pool.transaction(None, async |tx| -> Result<_, WriteError> {
        // The unique (machine, path) index collapses concurrent adoptions. A winner from
        // another project is refused rather than overwritten or passed to deletion.
        match kind {
            Kind::Worktree => {
                let other_machine: bool = tx.query_one(
                "SELECT EXISTS(SELECT 1 FROM worktrees WHERE worktree_path=$1 AND machine_id<>$2)",
                &[&canonical, &local],
            ).await?.get(0);
                if other_machine {
                    return Ok(Err(format!(
                        "Worktree path is registered on another machine: {canonical}"
                    )));
                }
                tx.execute(
                    "INSERT INTO worktrees(id,project_id,machine_id,worktree_path,branch_name,
                                       base_branch,last_activity_at)
                 VALUES(gen_random_uuid(),$1,$2,$3,$4,$5,now())
                 ON CONFLICT(machine_id,worktree_path) DO NOTHING",
                    &[
                        &project,
                        &local,
                        &canonical,
                        &inspected.branch_name,
                        &inspected.base_branch,
                    ],
                )
                .await?;
            }
            Kind::Clone => {
                tx.execute(
                    "INSERT INTO clones(id,project_id,machine_id,clone_path,branch_name,
                                    base_branch,remote_url)
                 VALUES(gen_random_uuid(),$1,$2,$3,$4,$5,$6)
                 ON CONFLICT(machine_id,clone_path) DO NOTHING",
                    &[
                        &project,
                        &local,
                        &canonical,
                        &inspected.branch_name,
                        &inspected.base_branch,
                        &inspected.remote_url,
                    ],
                )
                .await?;
            }
        }
        let row = tx
            .query_one(&format!("{query} FOR UPDATE"), &[&local, &canonical])
            .await?;
        if row.get::<_, Uuid>(1) != project {
            return Ok(Err(project_mismatch(kind, canonical)));
        }
        let id = row.get(0);
        let status = require_status(row.get(2))?;
        if matches!(kind, Kind::Clone) && status == "cleanup" {
            tx.execute(
                "UPDATE clones SET branch_name=$2, base_branch=$3, remote_url=$4, task_id=NULL,
             agent_session_id=NULL, status='active', cleanup_after=NULL, last_sync_at=NULL,
             updated_at=now() WHERE id=$1",
                &[
                    &id,
                    &inspected.branch_name,
                    &inspected.base_branch,
                    &inspected.remote_url,
                ],
            )
            .await?;
        }
        Ok(Ok(id))
    })
    .await
    .map_err(|error| error.0)
}
