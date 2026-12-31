use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use gobby_core::agent_build::{AGENT_BUILD_ROOT_KEY, validate_build_root};
use gobby_core::postgres_pool::{Pool, PoolSettings, Transaction};
use gobby_core::project::{find_project_root, read_project_id};
use tokio::time::timeout;
use uuid::Uuid;

use super::fs;

const DEADLINE: Duration = Duration::from_secs(3);

pub(super) struct Inputs {
    pub root: PathBuf,
    pub checkouts: Vec<PathBuf>,
    pub workspace: Option<Workspace>,
    pub cwd: PathBuf,
    pool: Arc<Pool>,
    machine: Uuid,
}

impl Inputs {
    pub(super) async fn current_checkouts(&self) -> Result<Vec<PathBuf>> {
        timeout(
            DEADLINE,
            self.pool
                .read_snapshot(async |tx| checkouts(tx, self.machine).await),
        )
        .await
        .ok()
        .and_then(Result::ok)
        .context("current checkout ownership could not be read")
    }
}

pub(super) struct Workspace {
    pool: Arc<Pool>,
    pub project: PathBuf,
    project_id: Uuid,
    machine: Uuid,
    pub sessions: BTreeMap<i64, bool>,
}

impl Workspace {
    pub(super) async fn confirm(&self, session: i64, was_ended: bool) -> Result<()> {
        const CHANGED: &str = "workspace ownership or session status changed";
        ensure!(receipt(&self.project, self.project_id), CHANGED);
        let seq = i32::try_from(session).context(CHANGED)?;
        let name = self
            .project
            .file_name()
            .and_then(|name| name.to_str())
            .context(CHANGED)?;
        let current = timeout(
            DEADLINE,
            self.pool.read_snapshot(async |tx| {
                let row = tx
                    .query_opt(
                        "SELECT s.status FROM sessions s JOIN projects p ON p.id = s.project_id
                 WHERE p.id = $1 AND s.machine_id = $2 AND s.seq_num = $3 AND p.name = $4
                   AND NOT EXISTS (SELECT 1 FROM projects other
                       WHERE other.id <> p.id AND lower(other.name) = lower(p.name)) LIMIT 1",
                        &[&self.project_id, &self.machine, &seq, &name],
                    )
                    .await?;
                row.map(|row| Ok::<_, anyhow::Error>(ended(row.try_get::<_, &str>(0)?)))
                    .transpose()
            }),
        )
        .await
        .ok()
        .and_then(Result::ok)
        .flatten();
        ensure!(
            current.is_some_and(|is_ended| !was_ended || is_ended)
                && receipt(&self.project, self.project_id),
            CHANGED
        );
        Ok(())
    }
}

pub(super) async fn read(home: &Path, cwd: &Path, url: &str) -> Result<Inputs> {
    let machine = gobby_core::machine::read_machine_id_from_home(home)?.parse::<Uuid>()?;
    let workspaces = home.join("agents_workspaces");
    let project = fs::open_dir(&workspaces)
        .ok()
        .and_then(|_| find_project_root(cwd))
        .and_then(|root| read_project_id(&root).ok())
        .and_then(|id| id.parse::<Uuid>().ok());
    let pool = Arc::new(
        Pool::build(
            url,
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-build-sweep".into(),
                acquire_timeout: DEADLINE,
            },
        )
        .map_err(|_| anyhow::anyhow!("build sweep hub configuration is invalid"))?,
    );
    let (configured, checkouts, workspace) = timeout(
        DEADLINE,
        pool.read_snapshot(async |tx| {
            let row = tx
                .query_opt(
                    "SELECT value FROM config_store WHERE key = $1",
                    &[&AGENT_BUILD_ROOT_KEY],
                )
                .await?;
            let configured = row.map(|row| row.try_get::<_, String>(0)).transpose()?;
            let checkouts = checkouts(tx, machine).await?;
            let workspace = match project {
                Some(id) => read_workspace(tx, &workspaces, id, machine, &pool).await?,
                None => None,
            };
            Ok::<_, anyhow::Error>((configured, checkouts, workspace))
        }),
    )
    .await
    .ok()
    .and_then(Result::ok)
    .context("build sweep hub could not be read")?;
    let value = configured
        .as_deref()
        .map(serde_json::from_str::<Option<String>>)
        .transpose()
        .map_err(|_| anyhow::anyhow!("invalid agent_build.build_root"))?
        .flatten();
    let root = validate_build_root(value.as_deref())
        .map_err(anyhow::Error::msg)?
        .unwrap_or_else(|| home.join("cache"));
    Ok(Inputs {
        root,
        checkouts,
        workspace,
        cwd: cwd.to_owned(),
        pool,
        machine,
    })
}

async fn checkouts(tx: &Transaction<'_>, machine: Uuid) -> Result<Vec<PathBuf>> {
    tx.query(
        "SELECT root_path FROM project_checkouts WHERE machine_id = $1
         UNION ALL SELECT worktree_path FROM worktrees WHERE machine_id = $1
         UNION ALL SELECT clone_path FROM clones WHERE machine_id = $1 AND status <> 'cleanup'",
        &[&machine],
    )
    .await?
    .into_iter()
    .map(|row| Ok(PathBuf::from(row.try_get::<_, String>(0)?)))
    .collect()
}

async fn read_workspace(
    tx: &Transaction<'_>,
    workspaces: &Path,
    project_id: Uuid,
    machine: Uuid,
    pool: &Arc<Pool>,
) -> Result<Option<Workspace>> {
    let Some(row) = tx.query_opt(
        "SELECT name FROM projects p WHERE p.id = $1 AND NOT EXISTS
         (SELECT 1 FROM projects other WHERE other.id <> p.id AND lower(other.name) = lower(p.name))",
        &[&project_id],
    ).await? else { return Ok(None) };
    let name: String = row.try_get(0)?;
    if !crate::agent_workspaces::valid_project_name(&name) {
        return Ok(None);
    }
    let project = workspaces.join(name);
    if !receipt(&project, project_id) {
        return Ok(None);
    }
    let sessions = tx.query(
        "SELECT seq_num, status FROM sessions WHERE project_id = $1 AND machine_id = $2 AND seq_num IS NOT NULL",
        &[&project_id, &machine],
    ).await?.into_iter().map(|row| Ok::<_, anyhow::Error>((
        i64::from(row.try_get::<_, i32>(0)?), ended(row.try_get::<_, &str>(1)?),
    ))).collect::<Result<_>>()?;
    Ok(Some(Workspace {
        pool: pool.clone(),
        project,
        project_id,
        machine,
        sessions,
    }))
}

fn receipt(project: &Path, id: Uuid) -> bool {
    let Some(name) = project.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    let Ok(dir) = fs::open_dir(&project.with_file_name(format!("{name}.git"))) else {
        return false;
    };
    let Ok(bytes) = fs::read_prefix(&dir, "workspace-project.json", 4096) else {
        return false;
    };
    serde_json::from_slice::<serde_json::Value>(&bytes)
        .is_ok_and(|value| value == serde_json::json!({"project_id": id, "name": name}))
}

fn ended(status: &str) -> bool {
    matches!(status, "completed" | "cancelled" | "closed")
        || gobby_sessions::lineage::TERMINAL_STATUSES.contains(&status)
}
