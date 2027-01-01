//! Shared checkout deletion transaction for HTTP, MCP, and recovery.

mod finalize;

use crate::checkout_gate::Principal;
#[cfg(unix)]
use crate::effects::LocalRemovalAdmission;
use crate::effects::{
    LocalRemovalSurface, LocalRemoveOutcome, LocalWorkspaceRemove, MachineEffects, WorkspaceMode,
    WorkspaceRemove,
};
use crate::hourly_isolation::{self, Candidate};
pub(crate) use finalize::{Finalization, RemovalIdentity, finalize_removed};
#[cfg(unix)]
use gobby_core::checkout_admission::removal::{ReceiptIntent, Reservation as CheckoutReservation};
use gobby_core::{
    admission::Caller,
    checkout_admission,
    deployment::{resolve_links, resolve_user_path},
    domain_error::{DomainError, DomainErrorClass},
    family::FamilyContext,
    machine::read_machine_id_from_home,
    postgres_pool::{FenceCapture, Pool, Transaction, TransactionError},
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
mod reference;
mod remote;
pub(crate) use local::try_key as try_admission_key;
pub use local::{HookCheckoutRemoval, remove_hook_checkout};
pub(crate) use reference::resolve_reference;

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
}

impl Cleanup<'_> {
    fn eligible(self, status: &str, version: &str) -> bool {
        let (expected, selected) = match self {
            Self::StaleWorktree(version) => ("abandoned", version),
            Self::ExpiredWorktree(version) => ("merged", version),
            Self::StaleClone(version) => ("stale", version),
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
/// The refusal of an MCP caller whose user does not own the row's machine.
pub(crate) const NOT_OWNED: &str = "machine_not_owned";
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

/// `project` binds a row found or adopted by path to the project that was validated for it. A
/// delete by id passes `None`: as in Python, the owner of the row's machine decides, whatever
/// the caller's project.
pub(crate) async fn delete(
    ctx: &FamilyContext,
    kind: Kind,
    id: Uuid,
    project: Option<Uuid>,
    caller: Option<&Principal>,
    options: Options,
    surface: LocalRemovalSurface,
) -> Result<Outcome, DomainError> {
    remove(
        ctx,
        (kind, id),
        project,
        caller,
        options,
        Removal::Direct(surface),
    )
    .await
    .map_err(|error| error.0)
}

pub(crate) async fn recover(
    ctx: &FamilyContext,
    kind: Kind,
    id: Uuid,
    version: &str,
    authority: &FenceCapture,
) -> Result<Outcome, DomainError> {
    remove(
        ctx,
        (kind, id),
        None,
        None,
        Options::default(),
        Removal::Recovery { version, authority },
    )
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
    };
    remove(
        ctx,
        (kind, id),
        Some(project),
        Some(caller),
        options,
        Removal::Cleanup(cleanup),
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
        Removal::Hourly(candidate),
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
    cleanup_target: Option<String>,
    prior: String,
    version: String,
    #[cfg(unix)]
    receipt: Option<gobby_core::checkout_admission::removal::Receipt>,
}

enum Removal<'a> {
    Direct(LocalRemovalSurface),
    Cleanup(Cleanup<'a>),
    Hourly(&'a Candidate),
    Recovery {
        version: &'a str,
        authority: &'a FenceCapture,
    },
}

async fn remove(
    ctx: &FamilyContext,
    target: (Kind, Uuid),
    project: Option<Uuid>,
    caller: Option<&Principal>,
    options: Options,
    removal: Removal<'_>,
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
        removal,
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
    removal: Removal<'_>,
) -> Result<Outcome, WriteError> {
    let RemovalServices {
        pool,
        effects,
        home,
        local,
        hook,
    } = services;
    let (kind, id) = target;
    let expired = matches!(removal, Removal::Cleanup(Cleanup::ExpiredWorktree(_)));
    let (surface, cleanup, hourly, captured) = match removal {
        Removal::Direct(surface) => (surface, None, None, None),
        Removal::Cleanup(cleanup) if expired => (
            LocalRemovalSurface::ExpiredWorktree,
            Some(cleanup),
            None,
            None,
        ),
        Removal::Cleanup(cleanup) => (LocalRemovalSurface::Mcp, Some(cleanup), None, None),
        Removal::Hourly(candidate) => (
            LocalRemovalSurface::HourlyExpiry,
            None,
            Some(candidate),
            None,
        ),
        Removal::Recovery { version, authority } => (
            LocalRemovalSurface::Recovery,
            None,
            None,
            Some((version, authority)),
        ),
    };
    let recovery = captured.is_some();
    let expiry = expired || hourly.is_some();
    let needs_target = expiry && matches!(kind, Kind::Worktree);
    let target_column = if needs_target || recovery && matches!(kind, Kind::Worktree) {
        "w.cleanup_target_branch"
    } else {
        "NULL::text"
    };
    let table = kind.table();
    let path_column = kind.path_column();
    let Some(selected) = local::select(pool, kind, id, target_column).await? else {
        return Ok(Outcome::Missing);
    };
    if matches!(caller, Some(Principal::Owner(user)) if selected.owner != Some(*user)) {
        return Err(DomainError::new(DomainErrorClass::Forbidden, NOT_OWNED).into());
    }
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
    let capture = captured.map_or_else(
        || pool.effective_capture(),
        |(_, authority)| authority.clone(),
    );
    if selected.machine == local {
        local::require_current(pool, &capture)?;
    }
    if needs_target && selected.cleanup_target.is_none() {
        return Ok(Outcome::Refused(refusal("merge_target_unresolvable")));
    }
    #[cfg(unix)]
    let _clone_lock = if matches!(kind, Kind::Clone) && selected.machine == local {
        let Some(lock) = crate::checkout_locks::clone(home, id).map_err(DomainError::internal)?
        else {
            return Ok(Outcome::Refused(refusal("clone_busy")));
        };
        Some(lock)
    } else {
        None
    };
    #[cfg(unix)]
    let witness = if selected.machine == local && !recovery {
        let Some(witness) = local::witness(
            kind,
            &selected,
            &options,
            matches!(removal, Removal::Direct(_)),
        )
        .await
        else {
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
    #[cfg(unix)]
    let intent = if retain {
        ReceiptIntent::Abandon
    } else if expiry {
        ReceiptIntent::Expire
    } else {
        ReceiptIntent::Delete
    };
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
                if expiry {
                    tx.query_one(
                        "SELECT set_config('lock_timeout', '5s', true),
                            set_config('statement_timeout', '10s', true)",
                        &[],
                    )
                    .await?;
                }
                let expired_only = if matches!(cleanup, Some(Cleanup::ExpiredWorktree(_))) {
                    format!(" AND w.cleanup_after < now() AND {CLEANUP_TASK_CLOSED}")
                } else {
                    String::new()
                };
                let row = tx
                    .query_opt(
                        &format!(
                            "SELECT w.project_id, w.machine_id, w.branch_name, w.{path_column},
                                w.base_branch, w.status, m.owner_user_id, pc.root_path,
                                w.agent_session_id, w.xmin::text, {target_column}
                         FROM {table} w JOIN machines m ON m.id=w.machine_id
                         LEFT JOIN project_checkouts pc
                           ON pc.project_id=w.project_id AND pc.machine_id=w.machine_id
                         WHERE w.id=$1{expired_only} FOR UPDATE OF w"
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
                if captured.is_some_and(|(version, _)| {
                    machine != local || prior != "deleting" || row.get::<_, &str>(9) != version
                }) {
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
                if (remote || expiry)
                    && crate::remote_stop::checkout_blocked_in(tx, machine, &path)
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
                if !remote {
                    local::require_current(pool, &capture)?;
                }
                let cleanup_target: Option<String> = row.get(10);
                if needs_target && cleanup_target.is_none() {
                    return Ok(Err(Outcome::Refused(refusal("merge_target_unresolvable"))));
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
                    let reservation = CheckoutReservation {
                        machine,
                        project: row_project,
                        row: id,
                        version: version.clone(),
                        kind: kind.admission_kind(),
                        path: PathBuf::from(&path),
                        source: PathBuf::from(&source),
                    };
                    Some(local::save(home, reservation, epoch, intent, witness).await?)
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
                    cleanup_target,
                    prior,
                    version,
                    #[cfg(unix)]
                    receipt,
                }))
            }
        };
    let reserved = if expiry {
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
        cleanup_target,
        prior,
        version: reservation,
        #[cfg(unix)]
        receipt,
    } = match reserved {
        Ok(reservation) => reservation,
        Err(outcome) => return Ok(outcome),
    };
    let remote = machine != local;
    #[cfg(unix)]
    let checkout = CheckoutReservation {
        machine,
        project: row_project,
        row: id,
        version: reservation.clone(),
        kind: kind.admission_kind(),
        path: PathBuf::from(&path),
        source: PathBuf::from(&source),
    };
    #[cfg(unix)]
    let receipt = if recovery && !remote {
        local::load_receipt(home, checkout.clone()).await
    } else {
        receipt
    };
    #[cfg(unix)]
    let recovery_expiry = recovery
        && receipt
            .as_ref()
            .is_some_and(|receipt| receipt.intent == ReceiptIntent::Expire);
    #[cfg(not(unix))]
    let recovery_expiry = false;
    let local_request = || LocalWorkspaceRemove {
        project_id: row_project,
        mode: kind.mode(),
        path: PathBuf::from(&path),
        branch_name: branch.clone(),
        source_root: PathBuf::from(&source),
        base_branch: base.clone(),
        force: !expiry && options.force,
        force_delete_branch: !expiry && options.force_delete_branch,
        merged_into: if expiry || recovery_expiry {
            cleanup_target.clone()
        } else {
            options.merged_into.clone()
        },
        surface,
        leaving_session,
        #[cfg(unix)]
        admission: Some(LocalRemovalAdmission {
            reservation: checkout.clone(),
            authority: capture.clone(),
        }),
    };
    #[cfg(unix)]
    let retain = retain
        || receipt
            .as_ref()
            .is_some_and(|receipt| receipt.intent == ReceiptIntent::Abandon);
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
        if let Outcome::Refused(reply) = &outcome
            && (!recovery || retain && reply["uncommitted_changes"] == true)
        {
            let restore = if recovery { "abandoned" } else { &prior };
            let restored =
                local::restore_prior_status(pool, table, id, restore, &reservation, local_path)
                    .await?;
            #[cfg(unix)]
            if restored && let Some(receipt) = receipt {
                local::remove_receipt(home, receipt).await;
            }
            #[cfg(not(unix))]
            let _ = restored;
        }
        return Ok(outcome);
    }
    let Some(artifacts) = finalize::finish_reserved(
        pool,
        RemovalIdentity {
            kind,
            id,
            project: row_project,
            machine,
            path: &path,
        },
        &reservation,
        (!remote).then_some(&capture),
        index_root.as_deref().and_then(Path::to_str),
        retain,
    )
    .await?
    else {
        return Ok(Outcome::Incomplete(json!({
            "success": false,
            "error_code": "worktree_removal_incomplete",
            "error": "Checkout removal could not be finalized because its reservation changed",
        })));
    };
    #[cfg(unix)]
    if let Some(receipt) = receipt {
        local::remove_receipt(home, receipt).await;
    }
    Ok(Outcome::Removed {
        id,
        project: row_project,
        machine,
        branch,
        path,
        artifacts,
        remote,
    })
}
