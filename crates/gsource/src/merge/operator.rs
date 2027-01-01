use std::path::{Path, PathBuf};

use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use serde_json::{Value, json};
use uuid::Uuid;

#[cfg(unix)]
use super::MergeResolver;

#[cfg(unix)]
mod effects;

#[derive(Clone, Copy)]
pub(crate) enum Access {
    ApiKey(Uuid),
    BreakGlass,
}

impl Access {
    fn user(self) -> Option<Uuid> {
        match self {
            Self::ApiKey(user) => Some(user),
            Self::BreakGlass => None,
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Scope {
    pub project: Uuid,
    pub machine: Uuid,
    pub access: Access,
}

struct Worktree {
    id: Uuid,
    registered_path: String,
    root: PathBuf,
}

pub(crate) struct Checkout {
    scope: Scope,
    worktree: Option<Worktree>,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum Error {
    #[error(transparent)]
    Store(#[from] TransactionError),
    #[error(transparent)]
    Pool(#[from] gobby_core::postgres_pool::PoolError),
    #[error(transparent)]
    Query(#[from] tokio_postgres::Error),
    #[error("checkout authority refused")]
    Refused,
    #[cfg(unix)]
    #[error("merge checkout outcome could not be confirmed")]
    Unsettled,
}

pub(crate) async fn locate(
    pool: &Pool,
    scope: Scope,
    cwd: &Path,
) -> Result<Option<Checkout>, Error> {
    let Ok(cwd) = tokio::fs::canonicalize(cwd).await else {
        return Ok(None);
    };
    let user = scope.access.user();
    let client = pool.get().await?;
    let rows = client
        .query(
            "SELECT w.id, w.worktree_path FROM worktrees w
         JOIN machines m ON m.id=w.machine_id JOIN projects p ON p.id=w.project_id
         WHERE w.project_id=$1 AND w.machine_id=$2 AND w.status='active'
           AND p.deleted_at IS NULL AND ($3::uuid IS NULL OR m.owner_user_id=$3)
         ORDER BY w.created_at DESC, w.id",
            &[&scope.project, &scope.machine, &user],
        )
        .await?;
    let project_root = client
        .query_opt(
            "SELECT c.root_path FROM project_checkouts c
         JOIN machines m ON m.id=c.machine_id JOIN projects p ON p.id=c.project_id
         WHERE c.project_id=$1 AND c.machine_id=$2 AND p.deleted_at IS NULL
           AND ($3::uuid IS NULL OR m.owner_user_id=$3)",
            &[&scope.project, &scope.machine, &user],
        )
        .await?;
    drop(client);
    for row in rows {
        let registered_path: String = row.try_get(1)?;
        let registered = Path::new(&registered_path);
        if !registered.is_absolute() {
            continue;
        }
        let Ok(root) = tokio::fs::canonicalize(registered).await else {
            continue;
        };
        if cwd.starts_with(&root) {
            return Ok(Some(Checkout {
                scope,
                worktree: Some(Worktree {
                    id: row.try_get(0)?,
                    registered_path,
                    root,
                }),
            }));
        }
    }
    if let Some(row) = project_root {
        let path: String = row.try_get(0)?;
        if Path::new(&path).is_absolute()
            && let Ok(root) = tokio::fs::canonicalize(path).await
            && cwd.starts_with(root)
        {
            return Ok(Some(Checkout {
                scope,
                worktree: None,
            }));
        }
    }
    Ok(None)
}

impl Checkout {
    async fn check(&self, tx: &Transaction<'_>, mutate: bool) -> Result<Option<String>, Error> {
        let Some(worktree) = &self.worktree else {
            return Ok(None);
        };
        if tokio::fs::canonicalize(&worktree.registered_path)
            .await
            .ok()
            .as_ref()
            != Some(&worktree.root)
        {
            return Err(Error::Refused);
        }
        let user = self.scope.access.user();
        let sql = "SELECT w.branch_name FROM worktrees w JOIN machines m ON m.id=w.machine_id
                   JOIN projects p ON p.id=w.project_id
                   WHERE w.id=$1 AND w.project_id=$2 AND w.machine_id=$3 AND w.worktree_path=$4
                     AND w.status='active' AND p.deleted_at IS NULL
                     AND ($5::uuid IS NULL OR m.owner_user_id=$5)
                     AND NOT EXISTS (SELECT 1 FROM worktrees other WHERE other.id<>w.id
                         AND other.machine_id=w.machine_id
                         AND other.worktree_path=w.worktree_path AND other.status='active')";
        let locked;
        let sql = if mutate {
            locked = format!("{sql} FOR UPDATE OF w FOR SHARE OF m,p");
            &locked
        } else {
            sql
        };
        let row = tx
            .query_opt(
                sql,
                &[
                    &worktree.id,
                    &self.scope.project,
                    &self.scope.machine,
                    &worktree.registered_path,
                    &user,
                ],
            )
            .await?
            .ok_or(Error::Refused)?;
        Ok(row.try_get(0)?)
    }

    pub(crate) async fn pending(&self, pool: &Pool) -> Result<Value, Error> {
        let Some(worktree) = &self.worktree else {
            return Ok(json!({"resolutions": []}));
        };
        pool.read_snapshot(async |tx| {
            self.check(tx, false).await?;
            let rows = tx
                .query(
                    "SELECT to_jsonb(r)-'git_operation' || jsonb_build_object('conflicts',
                    COALESCE((SELECT jsonb_agg(to_jsonb(c) ORDER BY c.created_at DESC,c.id)
                           FROM (SELECT * FROM merge_conflicts WHERE resolution_id=r.id
                                 ORDER BY created_at DESC,id LIMIT 100) c), '[]'::jsonb))
                 FROM merge_resolutions r WHERE r.worktree_id=$1 AND r.status='pending'
                 ORDER BY r.created_at DESC,r.id",
                    &[&worktree.id],
                )
                .await?;
            let resolutions = rows
                .iter()
                .map(|row| row.try_get::<_, Value>(0))
                .collect::<Result<Vec<_>, _>>()?;
            Ok(json!({"resolutions": resolutions}))
        })
        .await
    }

    pub(crate) async fn start(
        &self,
        pool: &Pool,
        source: &str,
        target: &str,
        strategy: &str,
    ) -> Result<Value, Error> {
        let Some(worktree) = &self.worktree else {
            return Ok(json!({"error": "No registered worktree in the current checkout"}));
        };
        let fence = pool.capture_fence();
        if !fence.is_current_for(pool) {
            return Err(Error::Refused);
        }
        fence.scope(pool.fenced_transaction(None, async |tx| {
            self.check(tx, true).await?;
            let select = "SELECT to_jsonb(r)-'git_operation' FROM merge_resolutions r
                          WHERE r.worktree_id=$1 AND r.source_branch=$2 AND r.target_branch=$3
                          ORDER BY r.created_at DESC,r.updated_at DESC,r.id LIMIT 1";
            let args: &[&(dyn tokio_postgres::types::ToSql + Sync)] = &[&worktree.id, &source, &target];
            if let Some(row) = tx.query_opt(select, args).await? {
                return Ok(json!({"resolution": row.try_get::<_, Value>(0)?}));
            }
            let namespace = Uuid::new_v5(&Uuid::NAMESPACE_URL, b"gobby:merge_resolutions");
            let identity = format!("{}\0{source}\0{target}", worktree.id);
            let id = Uuid::new_v5(&namespace, identity.as_bytes());
            tx.execute(
                "INSERT INTO merge_resolutions (id,worktree_id,source_branch,target_branch,status,tier_used)
                 VALUES ($1,$2,$3,$4,'pending',$5) ON CONFLICT (id) DO NOTHING",
                &[&id, &worktree.id, &source, &target, &strategy],
            ).await?;
            let row = tx.query_one(select, args).await?;
            Ok(json!({"resolution": row.try_get::<_, Value>(0)?}))
        })).await
    }

    pub(crate) async fn resolve(
        self,
        pool: &std::sync::Arc<Pool>,
        file: &str,
        strategy: &str,
        #[cfg(unix)] resolver: Option<&dyn MergeResolver>,
    ) -> Result<Value, Error> {
        let Some(worktree) = &self.worktree else {
            return Ok(missing_conflict(file));
        };
        let found: Option<Value> = pool.read_snapshot(async |tx| {
            self.check(tx, false).await?;
            let row = tx.query_opt(
                "SELECT to_jsonb(c) FROM merge_conflicts c JOIN merge_resolutions r ON r.id=c.resolution_id
                 WHERE r.worktree_id=$1 AND r.status='pending' AND c.file_path=$2
                 ORDER BY c.created_at DESC,c.id LIMIT 1",
                &[&worktree.id, &file],
            ).await?;
            row.map(|row| row.try_get(0).map_err(Error::from)).transpose()
        }).await?;
        let Some(conflict) = found else {
            return Ok(missing_conflict(file));
        };
        if strategy == "human" {
            return Ok(json!({"conflict": conflict}));
        }
        #[cfg(unix)]
        return self.resolve_ai(pool, conflict, resolver).await;
        #[cfg(not(unix))]
        Ok(
            json!({"error": "AI resolution failed", "conflict_found": true, "provider_unavailable": true}),
        )
    }

    pub(crate) async fn apply(self, pool: &std::sync::Arc<Pool>) -> Result<Value, Error> {
        #[cfg(unix)]
        return self.finish(pool, false).await;
        #[cfg(not(unix))]
        self.unsupported_effect(pool, false).await
    }

    pub(crate) async fn abort(self, pool: &std::sync::Arc<Pool>) -> Result<Value, Error> {
        #[cfg(unix)]
        return self.finish(pool, true).await;
        #[cfg(not(unix))]
        self.unsupported_effect(pool, true).await
    }

    #[cfg(not(unix))]
    async fn unsupported_effect(self, pool: &Pool, abort: bool) -> Result<Value, Error> {
        if self.pending(pool).await?["resolutions"]
            .as_array()
            .is_some_and(|rows| !rows.is_empty())
        {
            return Ok(
                json!({"cli_error": "Error: Native merge effects are unavailable on this host."}),
            );
        }
        Ok(no_active(abort))
    }
}

fn missing_conflict(file: &str) -> Value {
    json!({"cli_error": format!("Error: No conflict found for file '{file}'")})
}

fn no_active(abort: bool) -> Value {
    if abort {
        json!({"cli_error": "Error: No active merge operation to abort."})
    } else {
        json!({"cli_error": "Error: No active merge operation found."})
    }
}
