use gobby_agents::remote_stop::checkout_blocked_in;
use gobby_agents::spawn_resume::ResolvedResume;
use gobby_core::postgres_pool::{RowError, Transaction, TransactionError};
use uuid::Uuid;

use crate::node_commands::SpawnMode;

use super::request::SpawnArgs;

const STOP_NOT_PROVEN: &str = "Checkout waits for the proven stop of an earlier run";

#[derive(PartialEq, Eq)]
pub(super) struct Checkout {
    pub mode: SpawnMode,
    pub cwd: String,
    pub worktree: Option<Uuid>,
    pub clone: Option<Uuid>,
    pub branch: Option<String>,
}

impl Checkout {
    pub(super) fn mode_name(&self) -> &'static str {
        match self.mode {
            SpawnMode::Worktree => "worktree",
            SpawnMode::Clone => "clone",
            SpawnMode::Existing if self.worktree.is_some() => "worktree",
            SpawnMode::Existing if self.clone.is_some() => "clone",
            SpawnMode::None | SpawnMode::Existing => "none",
        }
    }
}

pub(super) struct CheckoutScope {
    pub project: Uuid,
    pub machine: Uuid,
    pub actor: Uuid,
}

pub(super) async fn resolve(
    tx: &Transaction<'_>,
    args: &SpawnArgs,
    resume: Option<&ResolvedResume>,
    root: &str,
    scope: CheckoutScope,
    definition_mode: Option<&str>,
) -> Result<Result<Checkout, &'static str>, TransactionError> {
    let explicit_root = args.project_path.is_some();
    let saved = resume.filter(|_| !explicit_root);
    let worktree = args
        .worktree_id
        .as_deref()
        .or_else(|| saved.and_then(|resume| resume.seat.worktree_id.as_deref()));
    let clone = args
        .clone_id
        .as_deref()
        .or_else(|| saved.and_then(|resume| resume.seat.clone_id.as_deref()));
    if worktree.is_some() && clone.is_some() {
        return Ok(Err("Choose one existing checkout"));
    }
    if let Some(reference) = worktree.or(clone) {
        let Ok(id) = Uuid::parse_str(reference) else {
            return Ok(Err("Invalid existing checkout id"));
        };
        let sql = if worktree.is_some() {
            "SELECT worktree_path, branch_name, agent_session_id FROM worktrees
             WHERE id = $1 AND project_id = $2 AND machine_id = $3 AND status = 'active'"
        } else {
            "SELECT clone_path, branch_name, agent_session_id FROM clones
             WHERE id = $1 AND project_id = $2 AND machine_id = $3 AND status = 'active'"
        };
        let Some(row) = tx
            .query_opt(sql, &[&id, &scope.project, &scope.machine])
            .await?
        else {
            return Ok(Err(
                "Existing checkout is unavailable on the launch machine",
            ));
        };
        let owner: Option<Uuid> = row.try_get(2).map_err(RowError::from)?;
        let resumed = resume.map(|resume| resume.target.session_id);
        if owner.is_some_and(|owner| owner != scope.actor && Some(owner) != resumed) {
            return Ok(Err("Existing checkout is owned by another session"));
        }
        let cwd: String = row.try_get(0).map_err(RowError::from)?;
        if checkout_blocked_in(tx, scope.machine, &cwd).await? {
            return Ok(Err(STOP_NOT_PROVEN));
        }
        return Ok(Ok(Checkout {
            mode: SpawnMode::Existing,
            cwd,
            worktree: worktree.map(|_| id),
            clone: clone.map(|_| id),
            branch: row.try_get(1).map_err(RowError::from)?,
        }));
    }
    let mode = match args.checkout_mode.as_deref().or(definition_mode) {
        Some("worktree") if resume.is_none() => SpawnMode::Worktree,
        Some("clone") if resume.is_none() => SpawnMode::Clone,
        _ => SpawnMode::None,
    };
    let cwd = if explicit_root {
        root
    } else {
        resume
            .and_then(|resume| resume.target.workspace_path.as_deref())
            .unwrap_or(root)
    };
    if mode == SpawnMode::None && checkout_blocked_in(tx, scope.machine, cwd).await? {
        return Ok(Err(STOP_NOT_PROVEN));
    }
    Ok(Ok(Checkout {
        mode,
        cwd: cwd.to_owned(),
        worktree: None,
        clone: None,
        branch: args.branch_name.clone(),
    }))
}
