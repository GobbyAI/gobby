//! Shared checkout deletion transaction for HTTP, MCP, and recovery.

use crate::effects::{
    DeliveryStage, LocalCheckoutInspection, LocalRemovalSurface, LocalRemoveOutcome,
    LocalWorkspaceRemove, MachineEffects, RemoveOutcome, WorkspaceMode, WorkspaceRemove,
};
use gobby_core::{
    admission::Caller,
    domain_error::{DomainError, DomainErrorClass},
    family::FamilyContext,
    machine::read_machine_id_from_home,
    postgres_pool::Pool,
};
use serde_json::{Value, json};
use std::{path::PathBuf, sync::Arc};
use uuid::Uuid;

#[derive(Clone, Copy)]
pub(crate) enum Kind {
    Worktree,
    Clone,
}
impl Kind {
    fn table(self) -> &'static str {
        match self {
            Self::Worktree => "worktrees",
            Self::Clone => "clones",
        }
    }
    fn path_column(self) -> &'static str {
        match self {
            Self::Worktree => "worktree_path",
            Self::Clone => "clone_path",
        }
    }
    fn mode(self) -> WorkspaceMode {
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
fn refusal(code: &str) -> Value {
    json!({"success": false, "error_code": code})
}

fn authorized(caller: &Caller, project: Uuid, owner: Option<Uuid>) -> bool {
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

async fn restore_prior_status(
    pool: &Pool,
    table: &str,
    id: Uuid,
    prior: &str,
) -> Result<(), DomainError> {
    let conn = pool.get().await.map_err(DomainError::internal)?;
    conn.execute(
        &format!(
            "UPDATE {table} SET status=$2, updated_at=now() WHERE id=$1 AND status='deleting'"
        ),
        &[&id, &prior],
    )
    .await
    .map_err(DomainError::internal)?;
    Ok(())
}

pub(crate) async fn delete(
    ctx: &FamilyContext,
    kind: Kind,
    id: Uuid,
    project: Option<Uuid>,
    caller: Option<&Caller>,
    options: Options,
    surface: LocalRemovalSurface,
) -> Result<Outcome, DomainError> {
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
    let recovery = surface == LocalRemovalSurface::Recovery;
    let table = kind.table();
    let path_column = kind.path_column();
    let mut conn = pool.get().await.map_err(DomainError::internal)?;
    let tx = conn.transaction().await.map_err(DomainError::internal)?;
    let row = tx.query_opt(&format!("SELECT w.project_id, w.machine_id, w.branch_name, w.{path_column}, w.base_branch, w.status, m.owner_user_id, pc.root_path, w.agent_session_id FROM {table} w JOIN machines m ON m.id=w.machine_id LEFT JOIN project_checkouts pc ON pc.project_id=w.project_id AND pc.machine_id=w.machine_id WHERE w.id=$1 FOR UPDATE OF w"), &[&id]).await.map_err(DomainError::internal)?;
    let Some(row) = row else {
        return Ok(Outcome::Missing);
    };
    let row_project: Uuid = row.get(0);
    let machine: Uuid = row.get(1);
    let branch: Option<String> = row.get(2);
    let path: String = row.get(3);
    let base: Option<String> = row.get(4);
    let prior: String = row.get(5);
    let owner: Option<Uuid> = row.get(6);
    let source: Option<String> = row.get(7);
    if project.is_some_and(|p| p != row_project)
        || caller.is_some_and(|c| !authorized(c, row_project, owner))
    {
        return Err(forbidden());
    }
    if recovery && (machine != local || prior != "deleting") {
        return Ok(Outcome::Refused(refusal("worktree_removal_in_progress")));
    }
    if !recovery && prior == "deleting" {
        return Ok(Outcome::Refused(refusal("worktree_removal_in_progress")));
    }
    let remote = machine != local;
    if remote && branch.is_none() {
        return Ok(Outcome::Refused(refusal("branch_required")));
    }
    if !remote {
        let bound = if matches!(kind, Kind::Worktree) {
            row.get::<_, Option<Uuid>>(8)
        } else {
            None
        };
        let occupied: bool = tx.query_one("SELECT EXISTS(SELECT 1 FROM sessions s WHERE s.machine_id=$1 AND s.status IN ('active','paused','waiting','idle','interrupted','awaiting_input','awaiting_approval','awaiting_handoff') AND (s.id=$2 OR s.workspace_path=$3 OR starts_with(s.workspace_path,$3 || '/')) AND (NOT EXISTS (SELECT 1 FROM agent_runs r WHERE r.child_session_id=s.id) OR EXISTS (SELECT 1 FROM agent_runs r WHERE r.child_session_id=s.id AND r.status IN ('queued','pending','running'))))", &[&machine,&bound,&path]).await.map_err(DomainError::internal)?.get(0);
        if occupied {
            return Ok(Outcome::Refused(
                json!({"success":false,"error_code":"worktree_in_use","error":"Live session is working in the checkout; it was not deleted"}),
            ));
        }
    }

    let Some(source) = source else {
        return Ok(Outcome::Refused(refusal("checkout_unresolved")));
    };
    tx.execute(
        &format!("UPDATE {table} SET status='deleting', updated_at=now() WHERE id=$1"),
        &[&id],
    )
    .await
    .map_err(DomainError::internal)?;
    tx.commit().await.map_err(DomainError::internal)?;
    drop(conn);
    let result = if remote {
        match effects
            .workspace_remove(
                machine,
                WorkspaceRemove {
                    project_id: row_project.to_string(),
                    mode: kind.mode(),
                    path: path.clone(),
                    branch_name: branch.clone().unwrap_or_default(),
                    source_root: source,
                    force: options.force,
                    force_delete_branch: options.force_delete_branch,
                    merged_into: options.merged_into,
                },
            )
            .await
        {
            Ok(RemoveOutcome::Removed) => None,
            Ok(outcome) => Some(Outcome::Refused(refusal(match outcome {
                RemoveOutcome::Dirty => "dirty",
                RemoveOutcome::Unmerged => "unmerged",
                RemoveOutcome::Busy => "workspace_busy",
                RemoveOutcome::Removed => unreachable!(),
            }))),
            Err(err) => {
                let refused = err.stage == Some(DeliveryStage::None);
                let stage = err.stage.map(|stage| match stage {
                    DeliveryStage::None => "none",
                    DeliveryStage::Partial => "partial",
                });
                let error = if err.code == "node_offline" {
                    "Target has no live channel"
                } else {
                    err.code.as_str()
                };
                let reply =
                    json!({"success":false,"error":error,"error_code":err.code,"stage":stage});
                Some(if refused {
                    Outcome::Refused(reply)
                } else {
                    Outcome::Incomplete(reply)
                })
            }
        }
    } else {
        match effects
            .local_workspace_remove(LocalWorkspaceRemove {
                project_id: row_project,
                mode: kind.mode(),
                path: PathBuf::from(&path),
                branch_name: branch.clone(),
                source_root: PathBuf::from(source),
                base_branch: base,
                force: options.force,
                force_delete_branch: options.force_delete_branch,
                merged_into: options.merged_into,
                surface,
            })
            .await
        {
            LocalRemoveOutcome::Removed => None,
            LocalRemoveOutcome::Refused {
                error,
                error_code,
                uncommitted_changes,
            } => {
                let mut reply = json!({"success": false, "error": error});
                if let Some(code) = error_code {
                    reply["error_code"] = json!(code);
                }
                if uncommitted_changes {
                    reply["uncommitted_changes"] = json!(true);
                }
                Some(Outcome::Refused(reply))
            }
            LocalRemoveOutcome::Incomplete {
                error, error_code, ..
            } if matches!(kind, Kind::Clone) && error_code != "cargo_target_cleanup_failed" => {
                if !recovery {
                    let _ = restore_prior_status(&pool, table, id, &prior).await;
                }
                return Ok(Outcome::Refused(
                    json!({"success":false,"error":format!("Failed to delete clone files: {error}")}),
                ));
            }
            LocalRemoveOutcome::Incomplete {
                error,
                error_code,
                git_deleted,
            } => {
                let mut reply = json!({"success": false, "error": error, "error_code": error_code});
                let deleted_field =
                    if matches!(kind, Kind::Clone) && error_code == "cargo_target_cleanup_failed" {
                        "files_deleted"
                    } else {
                        "git_deleted"
                    };
                reply[deleted_field] = json!(git_deleted);
                Some(Outcome::Incomplete(reply))
            }
        }
    };
    if let Some(outcome) = result {
        if matches!(outcome, Outcome::Refused(_)) && !recovery {
            restore_prior_status(&pool, table, id, &prior).await?;
        }
        return Ok(outcome);
    }
    let mut conn = pool.get().await.map_err(DomainError::internal)?;
    let tx = conn.transaction().await.map_err(DomainError::internal)?;
    let artifact_id = format!("{}_id", kind.name());
    let artifacts = tx.execute(&format!("UPDATE task_artifacts SET {artifact_id}=NULL, {path_column}=NULL WHERE {artifact_id}=$1"), &[&id]).await.map_err(DomainError::internal)?;
    tx.execute("UPDATE sessions SET workspace_path=NULL, workspace_generation=workspace_generation+1 WHERE project_id=$1 AND machine_id=$2 AND workspace_path=$3", &[&row_project, &machine, &path]).await.map_err(DomainError::internal)?;
    tx.execute(
        &format!("DELETE FROM {table} WHERE id=$1 AND status='deleting'"),
        &[&id],
    )
    .await
    .map_err(DomainError::internal)?;
    tx.commit().await.map_err(DomainError::internal)?;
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

pub(crate) async fn resolve_reference(
    ctx: &FamilyContext,
    kind: Kind,
    project: Uuid,
    caller: &Caller,
    id: Option<&str>,
    path: Option<&str>,
) -> Result<Result<Uuid, String>, DomainError> {
    let pool = ctx
        .serve_pool()
        .ok_or_else(|| unavailable("hub unavailable"))?;
    if let Some(path) = path {
        return adopt_path(ctx, &pool, kind, project, caller, path).await;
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

async fn adopt_path(
    ctx: &FamilyContext,
    pool: &Pool,
    kind: Kind,
    project: Uuid,
    caller: &Caller,
    path: &str,
) -> Result<Result<Uuid, String>, DomainError> {
    let local = read_machine_id_from_home(ctx.home())
        .ok()
        .and_then(|id| id.parse::<Uuid>().ok())
        .ok_or_else(|| unavailable("machine identity unavailable"))?;
    let conn = pool.get().await.map_err(DomainError::internal)?;
    let Some(context) = conn.query_opt(
        "SELECT p.name, pc.root_path, m.owner_user_id FROM project_checkouts pc JOIN projects p ON p.id=pc.project_id JOIN machines m ON m.id=pc.machine_id WHERE pc.project_id=$1 AND pc.machine_id=$2",
        &[&project, &local],
    ).await.map_err(DomainError::internal)? else {
        return Ok(Err("Unable to resolve project context".into()));
    };
    let owner: Option<Uuid> = context.get(2);
    if !authorized(caller, project, owner) {
        return Err(forbidden());
    }
    let table = kind.table();
    let column = kind.path_column();
    let query = format!("SELECT id, project_id FROM {table} WHERE machine_id=$1 AND {column}=$2");
    if let Some(row) = conn
        .query_opt(&query, &[&local, &path])
        .await
        .map_err(DomainError::internal)?
    {
        return Ok(if row.get::<_, Uuid>(1) == project {
            Ok(row.get(0))
        } else {
            Err(project_mismatch(kind, path))
        });
    }
    let request = LocalCheckoutInspection {
        project_id: project,
        project_name: context.get(0),
        mode: kind.mode(),
        path: PathBuf::from(path),
        source_root: PathBuf::from(context.get::<_, String>(1)),
    };
    drop(conn);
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
    let mut conn = pool.get().await.map_err(DomainError::internal)?;
    let tx = conn.transaction().await.map_err(DomainError::internal)?;
    // The unique (machine, path) index collapses concurrent adoptions. A winner from
    // another project is refused rather than overwritten or passed to deletion.
    match kind {
        Kind::Worktree => {
            tx.execute("INSERT INTO worktrees(id,project_id,machine_id,worktree_path,branch_name,base_branch,last_activity_at) VALUES(gen_random_uuid(),$1,$2,$3,$4,$5,now()) ON CONFLICT(machine_id,worktree_path) DO NOTHING", &[&project,&local,&canonical,&inspected.branch_name,&inspected.base_branch]).await.map_err(DomainError::internal)?;
        }
        Kind::Clone => {
            tx.execute("INSERT INTO clones(id,project_id,machine_id,clone_path,branch_name,base_branch,remote_url) VALUES(gen_random_uuid(),$1,$2,$3,$4,$5,$6) ON CONFLICT(machine_id,clone_path) DO NOTHING", &[&project,&local,&canonical,&inspected.branch_name,&inspected.base_branch,&inspected.remote_url]).await.map_err(DomainError::internal)?;
        }
    }
    let row = tx
        .query_one(&query, &[&local, &canonical])
        .await
        .map_err(DomainError::internal)?;
    if row.get::<_, Uuid>(1) != project {
        return Ok(Err(project_mismatch(kind, canonical)));
    }
    let id = row.get(0);
    tx.commit().await.map_err(DomainError::internal)?;
    Ok(Ok(id))
}
