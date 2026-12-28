use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, bail, ensure};
use gobby_core::checkout_admission::Key;
use gobby_core::deployment::resolve_user_path;
use gobby_core::postgres_pool::{FenceCapture, Pool, Transaction};
use gobby_core::session_variables::merge_variables_in;
use serde_json::{Map, Value, json};
use tokio::time::Instant;
use tokio_postgres::types::ToSql;
use uuid::Uuid;

use crate::node_commands::{SpawnMode, SpawnPayload, WorkspaceMode};
use crate::nodes::agents::{state::WorkspaceRecord, workspace};

const ISOLATION_WRITE_TIMEOUT: Duration = Duration::from_secs(30);

pub(super) async fn prepare(
    pool: &Arc<Pool>,
    home: &Path,
    machine: Uuid,
    payload: &SpawnPayload,
    cwd: &str,
) -> anyhow::Result<(PathBuf, Option<String>)> {
    match payload.workspace.mode {
        SpawnMode::None | SpawnMode::Existing => {
            let cwd = PathBuf::from(cwd);
            let cwd = tokio::task::spawn_blocking(move || cwd.canonicalize()).await??;
            return Ok((cwd, None));
        }
        SpawnMode::Worktree | SpawnMode::Clone => {}
    }
    let run = Uuid::parse_str(&payload.run_id)?;
    let project = Uuid::parse_str(&payload.project_id)?;
    let child = Uuid::parse_str(&payload.session_id)?;
    let home = home.to_owned();
    let source = PathBuf::from(&payload.source_root);
    let settings = payload.workspace.clone();
    let mut record = tokio::task::spawn_blocking(move || {
        workspace::plan_workspace(
            &run.to_string(),
            &project.to_string(),
            &source,
            &settings,
            &home,
        )
    })
    .await??
    .context("agent isolation plan is missing")?;
    pool.transaction_until(Instant::now() + ISOLATION_WRITE_TIMEOUT, None, async |tx| {
        acquire(tx, machine, &record.path).await?;
        let planned = serde_json::to_value(&record)?;
        let updated = tx.execute(
            "UPDATE agent_runs SET resume_metadata_json = resume_metadata_json || $4, updated_at = now()
             WHERE id = $1 AND child_session_id = $2 AND machine_id = $3 AND status = 'pending'
             AND NOT resume_metadata_json ? 'owned_isolation'",
            &[&run, &child, &machine, &json!({"owned_isolation": planned})],
        ).await?;
        ensure!(updated == 1, "agent isolation attempt is unavailable");
        let path = record.path.to_str().context("planned checkout path is not UTF-8")?;
        let occupied = tx.execute(
            "UPDATE sessions SET workspace_path=$3, workspace_generation=workspace_generation +
                CASE WHEN workspace_path IS DISTINCT FROM $3 THEN 1 ELSE 0 END
             WHERE id=$1 AND agent_run_id=$2",
            &[&child, &run, &path],
        ).await?;
        ensure!(occupied == 1, "agent seat changed during isolation preparation");
        Ok::<_, anyhow::Error>(())
    }).await?;
    let base_commit_sha = workspace::create(&record)
        .await
        .map_err(|_| anyhow::anyhow!("agent isolation could not be created"))?;
    workspace::observe_created(&mut record).await;
    pool.transaction_until(Instant::now() + ISOLATION_WRITE_TIMEOUT, None, async |tx| {
        acquire(tx, machine, &record.path).await?;
        let owned = serde_json::to_value(&record)?;
        let updated = tx.execute(
            "UPDATE agent_runs SET resume_metadata_json = resume_metadata_json || $4, updated_at = now()
             WHERE id = $1 AND child_session_id = $2 AND machine_id = $3 AND status = 'pending'
               AND resume_metadata_json ? 'owned_isolation'",
            &[&run, &child, &machine, &json!({"owned_isolation": owned})],
        ).await?;
        ensure!(updated == 1, "agent isolation changed during creation");
        Ok::<_, anyhow::Error>(())
    }).await?;
    ensure!(
        !crate::periodic::natives::checkout_isolation_active() || record.removal_witness.is_some(),
        "created agent isolation could not be verified"
    );
    pool.transaction_until(Instant::now() + ISOLATION_WRITE_TIMEOUT, None, async |tx| {
        bind(tx, run, project, child, machine, &record, &base_commit_sha).await
    })
    .await?;
    Ok((record.path, Some(record.branch_name)))
}

async fn bind(
    tx: &Transaction<'_>,
    run: Uuid,
    project: Uuid,
    child: Uuid,
    machine: Uuid,
    record: &WorkspaceRecord,
    base_commit_sha: &str,
) -> anyhow::Result<()> {
    let path = record
        .path
        .to_str()
        .context("agent isolation path is not UTF-8")?;
    acquire(tx, machine, &record.path).await?;
    let witness = record
        .removal_witness
        .clone()
        .context("checkout identity is missing")?;
    let root = record.path.clone();
    ensure!(
        tokio::task::spawn_blocking(move || witness.names_checkout(&root)).await?,
        "agent isolation changed before binding"
    );
    let (sql, worktree, clone, parameter_count) = match record.mode {
        WorkspaceMode::Worktree => (
            "INSERT INTO worktrees (id, project_id, machine_id, task_id, branch_name,
             worktree_path, base_branch, agent_session_id, status, base_commit_sha)
             SELECT id, $2, machine_id, task_id, $3, $4, $5, child_session_id, 'active', $7
             FROM agent_runs WHERE id = $1 AND machine_id = $6 AND status = 'pending'",
            Some(run),
            None,
            7,
        ),
        WorkspaceMode::Clone => (
            "INSERT INTO clones (id, project_id, machine_id, task_id, branch_name,
             clone_path, base_branch, agent_session_id, status)
             SELECT id, $2, machine_id, task_id, $3, $4, $5, child_session_id, 'active'
             FROM agent_runs WHERE id = $1 AND machine_id = $6 AND status = 'pending'",
            None,
            Some(run),
            6,
        ),
    };
    let key = if worktree.is_some() {
        "worktree_id"
    } else {
        "clone_id"
    };
    let mut vars = Map::new();
    vars.insert(key.to_owned(), json!(run));
    vars.insert("branch_name".to_owned(), json!(record.branch_name));
    merge_variables_in(tx, child, &vars).await?;
    let bound = tx
        .execute(
            "UPDATE sessions SET workspace_path = $3, git_branch = $4, updated_at = now()
         WHERE id = $1 AND agent_run_id = $2",
            &[&child, &run, &path, &record.branch_name],
        )
        .await?;
    ensure!(bound == 1, "agent seat changed during isolation setup");
    let parameters: [&(dyn ToSql + Sync); 7] = [
        &run,
        &project,
        &record.branch_name,
        &path,
        &record.base_branch,
        &machine,
        &base_commit_sha,
    ];
    let inserted = tx.execute(sql, &parameters[..parameter_count]).await?;
    ensure!(inserted == 1, "agent run changed during isolation setup");
    let metadata = json!({"owned_isolation": record, "cwd": path, "branch_name": record.branch_name,
        "worktree_id": worktree, "clone_id": clone});
    tx.execute(
        "UPDATE agent_runs SET worktree_id = $2, clone_id = $3,
         resume_metadata_json = resume_metadata_json || $4, updated_at = now() WHERE id = $1",
        &[&run, &worktree, &clone, &metadata],
    )
    .await?;
    Ok(())
}

pub(super) async fn compensate(pool: &Arc<Pool>, machine: Uuid, run: Uuid) -> anyhow::Result<()> {
    let capture = pool.effective_capture();
    let Some((record, version)) = reserve_removal(pool, machine, run).await? else {
        return Ok(());
    };
    let effect_pool = Arc::clone(pool);
    let effect_record = record.clone();
    let effect_version = version.clone();
    workspace::remove_with_check(&record, move || {
        tokio::runtime::Handle::current().block_on(check_removal_authority(
            &effect_pool,
            &capture,
            machine,
            run,
            &effect_record,
            effect_version.as_deref(),
        ))
    })
    .await
    .map_err(|_| anyhow::anyhow!("agent isolation removal failed"))?;
    pool.transaction(None, async |tx| {
        ensure!(
            compensation_is_current(tx, machine, run, &record, version.as_deref()).await?,
            "agent isolation reservation changed"
        );
        let path = record
            .path
            .to_str()
            .context("agent isolation path is not UTF-8")?;
        let owned = serde_json::to_value(&record)?;
        let removed = tx
            .execute(
                "UPDATE agent_runs SET worktree_id = NULL, clone_id = NULL,
             resume_metadata_json = resume_metadata_json - 'owned_isolation', updated_at = now()
             WHERE id = $1 AND machine_id = $2 AND status IN ('error', 'cancelled', 'timeout')
               AND started_at IS NULL AND resume_metadata_json->'owned_isolation' = $3",
                &[&run, &machine, &owned],
            )
            .await?;
        if removed != 1 {
            bail!("agent run changed during isolation removal");
        }
        if let Some(version) = &version {
            let (table, column) = registry(record.mode);
            tx.execute(
                &format!(
                    "DELETE FROM {table} WHERE id=$1 AND machine_id=$2 AND status='deleting'
                    AND {column}=$3 AND xmin::text=$4"
                ),
                &[&run, &machine, &path, &version],
            )
            .await?;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await
}

async fn check_removal_authority(
    pool: &Pool,
    capture: &FenceCapture,
    machine: Uuid,
    run: Uuid,
    record: &WorkspaceRecord,
    version: Option<&str>,
) -> bool {
    capture
        .clone()
        .scope(async {
            pool.fenced_transaction_until(
                Instant::now() + ISOLATION_WRITE_TIMEOUT,
                None,
                async |tx| {
                    let found = compensation_is_current(tx, machine, run, record, version).await?;
                    tx.check_external_authority(pool).await?;
                    Ok::<_, anyhow::Error>(found)
                },
            )
            .await
            .is_ok_and(|found| found && capture.is_current_for(pool))
        })
        .await
}

async fn reserve_removal(
    pool: &Pool,
    machine: Uuid,
    run: Uuid,
) -> anyhow::Result<Option<(WorkspaceRecord, Option<String>)>> {
    pool.transaction(None, async |tx| {
        let Some(row) = tx.query_opt(
            "SELECT resume_metadata_json->'owned_isolation', child_session_id FROM agent_runs
             WHERE id = $1 AND machine_id = $2 AND status IN ('error', 'cancelled', 'timeout')
               AND started_at IS NULL",
            &[&run, &machine],
        ).await? else {
            return Ok(None);
        };
        let Some(value) = row.try_get::<_, Option<Value>>(0)? else {
            return Ok(None);
        };
        let child: Uuid = row.try_get(1)?;
        let record: WorkspaceRecord = serde_json::from_value(value.clone())?;
        if record.reused || !record.created {
            return Ok(None);
        }
        acquire(tx, machine, &record.path).await?;
        let (table, column) = registry(record.mode);
        tx.query_opt(
            &format!("SELECT 1 FROM {table} WHERE id=$1 AND machine_id=$2 FOR UPDATE NOWAIT"),
            &[&run, &machine],
        ).await?;
        if tx.query_opt(
            "SELECT 1 FROM agent_runs WHERE id=$1 AND machine_id=$2
                AND status IN ('error', 'cancelled', 'timeout') AND started_at IS NULL
                AND resume_metadata_json->'owned_isolation'=$3 FOR UPDATE NOWAIT",
            &[&run, &machine, &value],
        ).await?.is_none() {
            return Ok(None);
        }
        let path = record.path.to_str().context("agent isolation path is not UTF-8")?;
        let updated = tx.query_opt(
            &format!("UPDATE {table} SET status='deleting', updated_at=now()
                 WHERE id=$1 AND machine_id=$2 AND {column}=$3 AND agent_session_id=$4
                   AND status IN ('active', 'deleting') RETURNING xmin::text"),
            &[&run, &machine, &path, &child],
        ).await?;
        if let Some(updated) = updated {
            return Ok(Some((record, Some(updated.try_get(0)?))));
        }
        // Creation was recorded before binding; no registration may have been published.
        let unbound: bool = tx.query_one(
            "SELECT NOT EXISTS(SELECT 1 FROM worktrees WHERE id = $1 OR (machine_id = $2 AND worktree_path = $3))
                AND NOT EXISTS(SELECT 1 FROM clones WHERE id = $1 OR (machine_id = $2 AND clone_path = $3))
                AND NOT EXISTS(SELECT 1 FROM sessions WHERE id <> $4 AND machine_id = $2
                               AND workspace_path = $3 AND status NOT IN ('expired', 'completed'))",
            &[&run, &machine, &path, &child],
        ).await?.try_get(0)?;
        Ok(unbound.then_some((record, None)))
    }).await
}

fn registry(mode: WorkspaceMode) -> (&'static str, &'static str) {
    match mode {
        WorkspaceMode::Worktree => ("worktrees", "worktree_path"),
        WorkspaceMode::Clone => ("clones", "clone_path"),
    }
}

async fn compensation_is_current(
    tx: &Transaction<'_>,
    machine: Uuid,
    run: Uuid,
    record: &WorkspaceRecord,
    version: Option<&str>,
) -> anyhow::Result<bool> {
    acquire(tx, machine, &record.path).await?;
    let path = record
        .path
        .to_str()
        .context("agent isolation path is not UTF-8")?;
    let (table, column) = registry(record.mode);
    let ready =
        if let Some(version) = version {
            tx.query_opt(
                &format!(
                    "SELECT 1 FROM {table} WHERE id=$1 AND machine_id=$2 AND {column}=$3
                 AND status='deleting' AND xmin::text=$4 FOR UPDATE NOWAIT"
                ),
                &[&run, &machine, &path, &version],
            )
            .await?
            .is_some()
        } else {
            tx.query_one(
            "SELECT NOT EXISTS(SELECT 1 FROM worktrees WHERE machine_id=$1 AND worktree_path=$2)
                 AND NOT EXISTS(SELECT 1 FROM clones WHERE machine_id=$1 AND clone_path=$2)",
            &[&machine, &path],
        ).await?.try_get(0)?
        };
    let owned = serde_json::to_value(record)?;
    Ok(ready && tx.query_opt(
        "SELECT 1 FROM agent_runs WHERE id=$1 AND machine_id=$2 AND started_at IS NULL
           AND status IN ('error','cancelled','timeout') AND resume_metadata_json->'owned_isolation'=$3
           FOR UPDATE NOWAIT",
        &[&run, &machine, &owned],
    ).await?.is_some())
}

async fn acquire(tx: &Transaction<'_>, machine: Uuid, path: &Path) -> anyhow::Result<()> {
    let path = path.to_owned();
    let root = tokio::task::spawn_blocking(move || resolve_user_path(&path)).await?;
    Key::new(machine, &root)?.try_acquire(tx).await?;
    Ok(())
}
