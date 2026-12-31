//! The hub's `worktrees` registry and the repository reads the native worktree ports make, at
//! Python's SQL (`storage/worktrees.py`, `worktrees/occupancy.py`) and Python's project
//! resolution. Rows are this hub's only: the machine is always the hub's.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use gobby_agents::effects::write_isolation_marker;
use gobby_agents::{HookCheckoutRemoval, remove_hook_checkout};
use gobby_core::checkout_admission::{Error as CheckoutError, Key};
use gobby_core::deployment::resolve_user_path;
use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use gobby_core::project::read_isolation_marker;
use gobby_core::route_family::BoxFut;
use gobby_sessions::hook_rows::HookMutationScope;
use serde_json::Value;
use tokio_postgres::error::SqlState;
use uuid::Uuid;

use crate::agent_effects::cargo_target::{build_root, cleanup_checkout_cargo_target_dir};
use crate::checkout_create_effects::CheckoutCreateEffects;
use crate::front_door::admission::agent::{ACTIVE_AGENT_RUN_STATUSES, LIVE_SESSION_STATUSES};
use crate::front_door::hook_execution::replay::{replay_binding, replay_binding_changed};
use crate::hook_handlers::composer::worktree_ports::WorktreeServices;
use crate::hook_handlers::worktree::native::{self, Owner, Registry};
use crate::hook_handlers::worktree::{
    CreateCheckout, CreateProject, Effect, PinnedBase, Record, WorktreeFailure,
};

pub(super) struct PgWorktreeRegistry {
    pool: Arc<Pool>,
    home: PathBuf,
    /// This hub's machine.
    hub: Uuid,
    checkout_admission: bool,
}

impl PgWorktreeRegistry {
    pub(super) fn new(pool: Arc<Pool>, home: PathBuf, hub: Uuid) -> Self {
        Self {
            pool,
            home,
            hub,
            checkout_admission: crate::periodic::natives::checkout_isolation_active(),
        }
    }

    #[cfg(test)]
    pub(super) fn with_checkout_admission(mut self) -> Self {
        self.checkout_admission = true;
        self
    }

    /// `get_by_path` (`storage/worktrees.py:271`).
    async fn row_at(&self, path: &Path) -> Effect<Option<Record>> {
        let client = self.pool.get().await.map_err(unavailable)?;
        let row = client
            .query_opt(
                "SELECT id, project_id, worktree_path, branch_name, base_branch FROM worktrees
                 WHERE worktree_path = $1 AND machine_id = $2",
                &[&text(path)?, &self.hub],
            )
            .await
            .map_err(unavailable)?;
        row.map(|row| read_record(&row)).transpose()
    }

    /// `get_by_branch` (`storage/worktrees.py:347`).
    async fn row_for(&self, project: Uuid, name: &str) -> Effect<Option<Record>> {
        let client = self.pool.get().await.map_err(unavailable)?;
        let row = client
            .query_opt(
                "SELECT id, project_id, worktree_path, branch_name, base_branch FROM worktrees
                 WHERE project_id = $1 AND branch_name = $2 AND machine_id = $3 LIMIT 1",
                &[&project, &name, &self.hub],
            )
            .await
            .map_err(unavailable)?;
        row.map(|row| read_record(&row)).transpose()
    }

    /// `has_path_on_other_machine` (`storage/worktrees.py:300`).
    async fn is_foreign(&self, path: &Path) -> Effect<bool> {
        let client = self.pool.get().await.map_err(unavailable)?;
        client
            .query_one(
                "SELECT EXISTS (SELECT 1 FROM worktrees
                 WHERE worktree_path = $1 AND machine_id <> $2)",
                &[&text(path)?, &self.hub],
            )
            .await
            .and_then(|row| row.try_get(0))
            .map_err(unavailable)
    }

    /// `refuse_occupied_worktree` (`worktrees/occupancy.py:15-71`): a live session of this
    /// machine works in the checkout, or claims its row. A spawned seat is live only while one
    /// of its runs is.
    async fn is_occupied(
        &self,
        path: &Path,
        record: Option<Uuid>,
        leaving: Option<Uuid>,
    ) -> Effect<bool> {
        let client = self.pool.get().await.map_err(unavailable)?;
        let rows = client
            .query(
                OCCUPANTS,
                &[
                    &record,
                    &&LIVE_SESSION_STATUSES[..],
                    &self.hub,
                    &&ACTIVE_AGENT_RUN_STATUSES[..],
                    &leaving,
                ],
            )
            .await
            .map_err(unavailable)?;
        let Some(workspaces) = workspaces(rows)? else {
            return Ok(true);
        };
        let path = path.to_owned();
        on_blocking_pool(move || Ok(holds(&workspaces, &path))).await
    }
}

/// The live sessions of this machine that may occupy a checkout: `$1` the row, `$2` live session
/// statuses, `$3` the machine, `$4` active run statuses, `$5` the leaving session.
const OCCUPANTS: &str = "WITH bound AS (SELECT agent_session_id FROM worktrees WHERE id = $1)
     SELECT s.workspace_path,
            COALESCE(s.id IN (SELECT agent_session_id FROM bound), FALSE)
     FROM sessions s
     WHERE s.status = ANY($2) AND s.machine_id = $3
       AND s.id IS DISTINCT FROM $5
       AND (s.workspace_path IS NOT NULL
            OR s.id IN (SELECT agent_session_id FROM bound))
       AND (NOT EXISTS (SELECT 1 FROM agent_runs r WHERE r.child_session_id = s.id)
            OR EXISTS (SELECT 1 FROM agent_runs r
                       WHERE r.child_session_id = s.id AND r.status = ANY($4)))";

/// The occupants' workspaces, or `None` when one of them claims the row itself.
fn workspaces(rows: Vec<tokio_postgres::Row>) -> Effect<Option<Vec<String>>> {
    let mut workspaces = Vec::new();
    for row in rows {
        if row.try_get(1).map_err(unavailable)? {
            return Ok(None);
        }
        workspaces.extend(row.try_get::<_, Option<String>>(0).map_err(unavailable)?);
    }
    Ok(Some(workspaces))
}

/// Whether any workspace lies in the checkout at `path`.
fn holds(workspaces: &[String], path: &Path) -> bool {
    let root = resolve_user_path(path);
    workspaces.iter().any(|workspace| {
        !workspace.is_empty() && resolve_user_path(Path::new(workspace)).starts_with(&root)
    })
}

/// `create` (`storage/worktrees.py:148`).
const INSERT_ROW: &str = "INSERT INTO worktrees (id, project_id, machine_id, task_id, branch_name,
         worktree_path, base_branch, agent_session_id, status, last_activity_at, workspace_role)
     VALUES ($1, $2, $3, NULL, $4, $5, $6, NULL, 'active', now(), 'task')";

/// Why an adoption's transaction ended without a row.
enum Adoption {
    Refused(&'static str),
    Failed(TransactionError),
    BindingChanged,
}

impl From<TransactionError> for Adoption {
    fn from(error: TransactionError) -> Self {
        Self::Failed(error)
    }
}

impl From<tokio_postgres::Error> for Adoption {
    fn from(error: tokio_postgres::Error) -> Self {
        Self::Failed(error.into())
    }
}

/// A database failure. The text reaches the agent and the log, so it never carries the error,
/// which can name the hub's address.
fn unavailable<E>(_: E) -> WorktreeFailure {
    WorktreeFailure("Worktree registry is unavailable".into())
}

fn failed(error: impl std::fmt::Display) -> WorktreeFailure {
    WorktreeFailure(error.to_string())
}

fn text(path: &Path) -> Effect<&str> {
    path.to_str()
        .ok_or_else(|| WorktreeFailure("Checkout path is not UTF-8".into()))
}

/// A row with no branch or base reads as empty text, which the Git side treats as absent.
fn read_record(row: &tokio_postgres::Row) -> Effect<Record> {
    let read = |column: usize| {
        row.try_get::<_, Option<String>>(column)
            .map(Option::unwrap_or_default)
            .map_err(unavailable)
    };
    Ok(Record {
        id: row.try_get(0).map_err(unavailable)?,
        project_id: row.try_get(1).map_err(unavailable)?,
        path: read(2)?.into(),
        branch: read(3)?,
        base_branch: read(4)?,
    })
}

/// `delete` (`storage/worktrees.py:512`): every session bound to the row's path loses that
/// binding, then the row goes.
async fn lock_replay_owner(
    txn: &Transaction<'_>,
    binding: Option<(Uuid, HookMutationScope)>,
    hub: Uuid,
    owner: Option<Owner>,
) -> Result<Option<Uuid>, Adoption> {
    let Some((session, scope)) = binding else {
        return Ok(None);
    };
    if scope.machine_id != hub
        || owner.is_some_and(|owner| {
            owner.session != Some(session)
                || owner.machine != hub
                || owner.project != scope.project_id
        })
    {
        return Err(Adoption::BindingChanged);
    }
    let current = txn.query_opt(
        "SELECT id FROM sessions WHERE id = $1 AND machine_id = $2 AND project_id = $3 FOR NO KEY UPDATE",
        &[&session, &hub, &scope.project_id],
    ).await?;
    current
        .map(|_| Some(scope.project_id))
        .ok_or(Adoption::BindingChanged)
}

fn write_failure(error: Adoption) -> WorktreeFailure {
    match error {
        Adoption::Refused(why) => WorktreeFailure(why.into()),
        Adoption::Failed(error) => unavailable(error),
        Adoption::BindingChanged => {
            replay_binding_changed();
            WorktreeFailure("The replayed session's worktree scope changed".into())
        }
    }
}

async fn delete_row(
    txn: &Transaction<'_>,
    hub: Uuid,
    id: Uuid,
    project: Option<Uuid>,
) -> Result<(), TransactionError> {
    txn.execute(
        "UPDATE sessions SET workspace_path = NULL,
                workspace_generation = workspace_generation + 1, updated_at = NOW()
         WHERE workspace_path = (SELECT worktree_path FROM worktrees
                                 WHERE id = $1 AND machine_id = $2
                                   AND ($3::uuid IS NULL OR project_id = $3))
           AND ($3::uuid IS NULL OR (project_id = $3 AND machine_id = $2))",
        &[&id, &hub, &project],
    )
    .await?;
    txn.execute(
        "DELETE FROM worktrees WHERE id = $1 AND machine_id = $2
           AND ($3::uuid IS NULL OR project_id = $3)",
        &[&id, &hub, &project],
    )
    .await?;
    Ok(())
}

async fn checkout_keys(
    tx: &Transaction<'_>,
    machine: Uuid,
    path: &Path,
    previous: Option<&Path>,
) -> Result<(), Adoption> {
    let paths = [Some(path.to_owned()), previous.map(Path::to_owned)];
    let entered = paths.clone();
    let roots = tokio::task::spawn_blocking(move || {
        entered
            .into_iter()
            .flatten()
            .map(|path| resolve_user_path(&path))
            .collect::<Vec<_>>()
    })
    .await
    .map_err(|_| Adoption::Refused("Checkout path is unavailable"))?;
    let mut ordered: Vec<_> = roots.iter().collect();
    ordered.sort_unstable();
    ordered.dedup();
    for root in ordered {
        let key = Key::new(machine, root)
            .map_err(|_| Adoption::Refused("Checkout path is unavailable"))?;
        key.try_acquire(tx).await.map_err(|error| match error {
            CheckoutError::Busy => Adoption::Refused("Checkout is busy"),
            CheckoutError::Stale => Adoption::Refused("Checkout changed"),
            CheckoutError::Transaction(error) => error.into(),
        })?;
    }
    let stable = tokio::task::spawn_blocking(move || {
        paths
            .into_iter()
            .flatten()
            .zip(roots)
            .all(|(path, root)| resolve_user_path(&path) == root)
    })
    .await
    .map_err(|_| Adoption::Refused("Checkout path is unavailable"))?;
    if !stable {
        return Err(Adoption::Refused("Checkout changed"));
    }
    Ok(())
}

/// Wait for a registry read from the checkout effect, which holds its worker.
fn wait<T>(work: impl Future<Output = T>) -> T {
    tokio::task::block_in_place(|| tokio::runtime::Handle::current().block_on(work))
}

async fn on_blocking_pool<T: Send + 'static>(
    work: impl FnOnce() -> Effect<T> + Send + 'static,
) -> Effect<T> {
    tokio::task::spawn_blocking(work)
        .await
        .unwrap_or_else(|error| Err(failed(error)))
}

/// The project folder holding `path` and its metadata, as Python's `get_project_context` finds
/// them: the nearest `.gobby/project.json`, or nothing when that file is not an object.
fn project_context(path: &Path) -> Option<(PathBuf, Value)> {
    let resolved = resolve_user_path(path);
    let root = resolved
        .ancestors()
        .find(|folder| folder.join(".gobby/project.json").exists())?;
    let metadata = std::fs::read(root.join(".gobby/project.json")).ok()?;
    let metadata: Value = serde_json::from_slice(&metadata).ok()?;
    metadata.is_object().then(|| (root.to_owned(), metadata))
}

impl Registry for PgWorktreeRegistry {
    type Permit<'a> = ();

    fn acquire<'a>(
        &'a self,
        owner: Owner,
        path: &Path,
        expected: Option<Uuid>,
    ) -> Effect<Self::Permit<'a>> {
        let refuse = |why: &str| Err(WorktreeFailure(why.into()));
        if owner.machine != self.hub {
            return refuse("Worktree machine scope mismatch");
        }
        wait(async {
            if self.is_foreign(path).await? {
                return refuse("Checkout belongs to another machine");
            }
            let current = self.row_at(path).await?;
            if current
                .as_ref()
                .is_some_and(|row| row.project_id != owner.project)
            {
                return refuse("Checkout belongs to another project");
            }
            if expected.is_some() && current.map(|row| row.id) != expected {
                return refuse("Worktree record changed");
            }
            if self.is_occupied(path, expected, owner.session).await? {
                return refuse("Checkout is in use by a live session");
            }
            Ok(())
        })
    }

    fn clean_cargo(&self, owner: Owner, record: &Record) -> Effect<()> {
        if owner.machine != self.hub || record.project_id != owner.project {
            return Err(WorktreeFailure("Worktree record scope mismatch".into()));
        }
        tokio::task::block_in_place(|| {
            let build_root = build_root(&self.home, &self.pool)
                .map_err(|_| failed("agent_build.build_root could not be read or is invalid"))?;
            cleanup_checkout_cargo_target_dir(
                &build_root,
                &record.path,
                &record.project_id.to_string(),
            )
            .map_or(Ok(()), |error| Err(WorktreeFailure(error)))
        })
    }

    fn remove_via_admission(
        &self,
        owner: Owner,
        request: &crate::hook_handlers::worktree::RemoveCheckout<'_>,
    ) -> Option<Effect<()>> {
        if !self.checkout_admission {
            return None;
        }
        let Some(record) = request.record else {
            return Some(Err(WorktreeFailure(
                "Checkout must be registered before removal".into(),
            )));
        };
        if owner.machine != self.hub
            || owner.project != record.project_id
            || owner.session != request.leaving_session
        {
            return Some(Err(WorktreeFailure("Checkout scope changed".into())));
        }
        let effects = crate::agent_effects::AgentEffects::new(
            self.home.clone(),
            None,
            Arc::clone(&self.pool),
        );
        Some(
            wait(remove_hook_checkout(
                &self.pool,
                &effects,
                &self.home,
                HookCheckoutRemoval {
                    machine: self.hub,
                    project: owner.project,
                    id: record.id,
                    path: request.path,
                    source: request.repo,
                    leaving_session: request.leaving_session,
                },
            ))
            .map_err(|_| {
                WorktreeFailure("Checkout removal was refused or remains incomplete".into())
            }),
        )
    }

    fn replace(
        &self,
        owner: Owner,
        existing: Option<&Record>,
        request: &CreateCheckout<'_>,
    ) -> Effect<Uuid> {
        if owner.machine != self.hub {
            return Err(WorktreeFailure("Worktree machine scope mismatch".into()));
        }
        let id = Uuid::new_v4();
        let path = text(request.path)?;
        let previous = existing
            .map(|record| text(&record.path).map(|path| (record.id, path)))
            .transpose()?;
        let binding = replay_binding();
        wait(self.pool.transaction(None, async |txn| {
            checkout_keys(
                txn,
                self.hub,
                request.path,
                previous.map(|(_, path)| Path::new(path)),
            )
            .await?;
            let project = lock_replay_owner(txn, binding, self.hub, Some(owner)).await?;
            if let Some((previous_id, previous_path)) = previous {
                let current = txn
                    .query_opt(
                        "SELECT 1 FROM worktrees WHERE id=$1 AND machine_id=$2 AND project_id=$3
                     AND worktree_path=$4 AND status IS DISTINCT FROM 'deleting' FOR UPDATE",
                        &[&previous_id, &self.hub, &owner.project, &previous_path],
                    )
                    .await?;
                if current.is_none() {
                    return Err(Adoption::Refused("Checkout changed"));
                }
                delete_row(txn, self.hub, previous_id, project).await?;
            }
            txn.execute(
                INSERT_ROW,
                &[
                    &id,
                    &owner.project,
                    &self.hub,
                    &request.name,
                    &path,
                    &request.base.branch,
                ],
            )
            .await?;
            Ok::<_, Adoption>(id)
        }))
        .map_err(write_failure)
    }

    /// One transaction: no row of another machine at the path, none of this machine, and no
    /// live occupant other than the owner's session, then a plain insert. A row another writer
    /// commits first, or while this insert waits on it, fails the insert on
    /// `idx_worktrees_path` or `idx_worktrees_branch` (23505), which refuses. Nothing is ever
    /// deleted or replaced.
    fn adopt(&self, owner: Owner, request: &CreateCheckout<'_>) -> Effect<Uuid> {
        if owner.machine != self.hub {
            return Err(WorktreeFailure("Worktree machine scope mismatch".into()));
        }
        let id = Uuid::new_v4();
        let path = text(request.path)?;
        let binding = replay_binding();
        let adopted = wait(self.pool.transaction(None, async |txn| {
            checkout_keys(txn, self.hub, request.path, None).await?;
            lock_replay_owner(txn, binding, self.hub, Some(owner)).await?;
            let foreign: bool = txn
                .query_one(
                    "SELECT EXISTS (SELECT 1 FROM worktrees
                     WHERE worktree_path = $1 AND machine_id <> $2)",
                    &[&path, &self.hub],
                )
                .await?
                .try_get(0)?;
            if foreign {
                return Err(Adoption::Refused("Checkout belongs to another machine"));
            }
            if txn
                .query_opt(
                    "SELECT 1 FROM worktrees WHERE worktree_path = $1 AND machine_id = $2",
                    &[&path, &self.hub],
                )
                .await?
                .is_some()
            {
                return Err(Adoption::Refused("Checkout is already registered"));
            }
            let occupants = txn
                .query(
                    OCCUPANTS,
                    &[
                        &None::<Uuid>,
                        &&LIVE_SESSION_STATUSES[..],
                        &self.hub,
                        &&ACTIVE_AGENT_RUN_STATUSES[..],
                        &owner.session,
                    ],
                )
                .await?;
            let held = workspaces(occupants)
                .map_err(|_| Adoption::Refused("Worktree registry is unavailable"))?;
            if held.is_none_or(|workspaces| holds(&workspaces, request.path)) {
                return Err(Adoption::Refused("Checkout is in use by a live session"));
            }
            let params: [&(dyn tokio_postgres::types::ToSql + Sync); 6] = [
                &id,
                &owner.project,
                &self.hub,
                &request.name,
                &path,
                &request.base.branch,
            ];
            match txn.execute(INSERT_ROW, &params).await {
                Ok(_) => Ok(id),
                Err(TransactionError::Server(error))
                    if error.code() == Some(&SqlState::UNIQUE_VIOLATION) =>
                {
                    Err(Adoption::Refused(
                        "Checkout or branch is already registered",
                    ))
                }
                Err(error) => Err(error.into()),
            }
        }));
        adopted.map_err(write_failure)
    }
}

impl WorktreeServices for PgWorktreeRegistry {
    /// `resolve_project_context` (`mcp_proxy/tools/worktrees/_helpers.py:63-117`).
    fn project<'a>(&'a self, cwd: Option<&'a Path>) -> BoxFut<'a, Effect<Option<CreateProject>>> {
        let cwd = cwd.map(Path::to_owned);
        Box::pin(on_blocking_pool(move || {
            Ok(cwd
                .filter(|cwd| cwd.exists())
                .and_then(|cwd| project_context(&cwd))
                .map(|(repo, metadata)| CreateProject {
                    repo,
                    project_id: metadata
                        .get("id")
                        .and_then(Value::as_str)
                        .and_then(|id| id.parse().ok()),
                }))
        }))
    }

    fn base<'a>(&'a self, project: &'a CreateProject) -> BoxFut<'a, Effect<PinnedBase>> {
        let repo = project.repo.clone();
        Box::pin(on_blocking_pool(move || {
            gobby_agents::select_base(&repo, None)
                .map(|base| PinnedBase {
                    branch: base.branch,
                    commit: base.commit,
                })
                .map_err(|failure| failed(failure.error()))
        }))
    }

    fn branch<'a>(&'a self, project: Uuid, name: &'a str) -> BoxFut<'a, Effect<Option<Record>>> {
        Box::pin(self.row_for(project, name))
    }

    fn checkout_head<'a>(
        &'a self,
        _: &'a CreateProject,
        record: &'a Record,
    ) -> BoxFut<'a, Effect<Option<String>>> {
        let checkout = record.path.clone();
        Box::pin(on_blocking_pool(move || native::read_head(&checkout)))
    }

    fn branch_tip<'a>(
        &'a self,
        project: &'a CreateProject,
        name: &'a str,
    ) -> BoxFut<'a, Effect<Option<String>>> {
        let (repo, name) = (project.repo.clone(), name.to_owned());
        Box::pin(on_blocking_pool(move || {
            native::read_branch_tip(&repo, &name)
        }))
    }

    fn delete(&self, id: Uuid) -> BoxFut<'_, Effect<()>> {
        let binding = replay_binding();
        Box::pin(async move {
            self.pool
                .transaction(None, async |txn| {
                    let path = if self.checkout_admission {
                        let Some(row) = txn
                            .query_opt(
                                "SELECT worktree_path FROM worktrees WHERE id=$1 AND machine_id=$2",
                                &[&id, &self.hub],
                            )
                            .await?
                        else {
                            return Ok(());
                        };
                        let path: String = row.try_get(0)?;
                        checkout_keys(txn, self.hub, Path::new(&path), None).await?;
                        Some(path)
                    } else {
                        None
                    };
                    let project = lock_replay_owner(txn, binding, self.hub, None).await?;
                    if let Some(path) = path && txn.query_opt(
                        "SELECT 1 FROM worktrees WHERE id=$1 AND machine_id=$2 AND worktree_path=$3
                         AND status IS DISTINCT FROM 'deleting' FOR UPDATE",
                        &[&id, &self.hub, &path],
                    ).await?.is_none() {
                        return Err(Adoption::Refused("Checkout changed"));
                    }
                    delete_row(txn, self.hub, id, project).await?;
                    Ok::<_, Adoption>(())
                })
                .await
                .map_err(write_failure)
        })
    }

    fn copy_metadata<'a>(&'a self, request: &'a CreateCheckout<'a>) -> BoxFut<'a, Effect<()>> {
        Box::pin(async move {
            let project = request
                .project
                .project_id
                .ok_or_else(|| WorktreeFailure("Worktree project unavailable".into()))?;
            let effects = CheckoutCreateEffects::new(self.home.clone(), Arc::clone(&self.pool));
            write_isolation_marker(
                &effects,
                project,
                &request.project.repo,
                request.path,
                &request.base.commit,
            )
            .await
            .map_err(|error| WorktreeFailure(error.message(request.path)))
        })
    }

    /// `get_workflow_project_path` (`utils/project_context.py:270-297`). The parent comes from
    /// the isolation marker alone, and only when the marker names both parent fields.
    fn repo<'a>(&'a self, path: &'a Path) -> BoxFut<'a, Option<PathBuf>> {
        let path = path.to_owned();
        Box::pin(async move {
            on_blocking_pool(move || {
                Ok(project_context(&path).map(|(root, _)| {
                    read_isolation_marker(&root)
                        .filter(|marker| marker.parent_project_id.is_some())
                        .and_then(|marker| marker.parent_project_path)
                        .map_or(root, PathBuf::from)
                }))
            })
            .await
            .unwrap_or_default()
        })
    }

    fn foreign<'a>(&'a self, path: &'a Path) -> BoxFut<'a, Effect<bool>> {
        Box::pin(self.is_foreign(path))
    }

    fn record<'a>(&'a self, path: &'a Path) -> BoxFut<'a, Effect<Option<Record>>> {
        Box::pin(self.row_at(path))
    }

    fn registration_gone<'a>(
        &'a self,
        repo: &'a Path,
        record: &'a Record,
    ) -> BoxFut<'a, Effect<bool>> {
        let (repo, path) = (repo.to_owned(), record.path.clone());
        let branch = record.branch.clone();
        Box::pin(on_blocking_pool(move || {
            native::registration_gone(&repo, &path, &branch)
        }))
    }

    fn occupied<'a>(
        &'a self,
        path: &'a Path,
        record: Option<Uuid>,
        leaving: Option<Uuid>,
    ) -> BoxFut<'a, Effect<bool>> {
        Box::pin(self.is_occupied(path, record, leaving))
    }
}
