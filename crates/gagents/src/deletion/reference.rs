//! Which row a delete names: an id, a unique worktree prefix, or a path it adopts first.

use super::{Kind, WriteError, authorized, forbidden, local, require_status, unavailable};
use crate::{
    checkout_gate::Principal,
    effects::{LocalCheckoutInspection, MachineEffects},
};
use gobby_core::{
    deployment::{resolve_links, resolve_user_path},
    domain_error::DomainError,
    family::FamilyContext,
    machine::read_machine_id_from_home,
    postgres_pool::Pool,
};
use std::{path::PathBuf, sync::Arc};
use uuid::Uuid;

/// Without a project an id or prefix reaches every project; the delete itself authorizes the
/// row it finds. Adopting a path needs the project.
pub(crate) async fn resolve_reference(
    ctx: &FamilyContext,
    kind: Kind,
    project: Option<Uuid>,
    caller: &Principal,
    id: Option<&str>,
    path: Option<&str>,
    project_path: Option<&str>,
) -> Result<Result<Uuid, String>, DomainError> {
    let pool = ctx
        .serve_pool()
        .ok_or_else(|| unavailable("hub unavailable"))?;
    if let Some(path) = path {
        let project = project.ok_or_else(|| unavailable("project unavailable"))?;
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
    let rows = conn.query("SELECT id FROM worktrees WHERE ($1::uuid IS NULL OR project_id=$1) AND left(id::text,length($2))=$2 ORDER BY id LIMIT 2", &[&project, &reference]).await.map_err(DomainError::internal)?;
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
            local::validate_adoption_project_path(project, &project_path, &root)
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
