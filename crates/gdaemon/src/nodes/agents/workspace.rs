//! Workspace lifecycle for node-run agents: plan, prepare, remove, retry removals.

use super::{NodeAgents, removal_lock::RemovalLock, state::WorkspaceRecord};
#[cfg(unix)]
use super::{
    repair::{self, RepairEnv},
    state::RunPhase,
};
use crate::node_commands::{SpawnMode, SpawnWorkspace, WorkspaceMode};
use anyhow::{Context, Result, ensure};
#[cfg(unix)]
use gobby_core::checkout_admission::{self, removal::legacy_worktree_removed};
#[cfg(unix)]
use gobby_core::daemon_git::{DaemonGit, GitOutcome, GitRequest};
use gobby_core::git_child::{GitExit, run_git};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::process::Command;

#[cfg(unix)]
pub mod custody;
#[cfg(unix)]
pub mod source;

/// Resolves the workspace record a spawn asks for. `None` means `none` mode,
/// which runs in `source_root` with no record.
pub fn plan_workspace(
    run_id: &str,
    project_id: &str,
    source_root: &Path,
    workspace: &SpawnWorkspace,
    home: &Path,
) -> Result<Option<WorkspaceRecord>> {
    let mode = match workspace.mode {
        SpawnMode::None => return Ok(None),
        SpawnMode::Existing => {
            return existing_record(project_id, source_root, workspace, home).map(Some);
        }
        SpawnMode::Worktree => WorkspaceMode::Worktree,
        SpawnMode::Clone => WorkspaceMode::Clone,
    };
    ensure_component("run id", run_id)?;
    ensure_component("project id", project_id)?;
    let branch = workspace
        .branch_name
        .as_deref()
        .context("worktree and clone workspaces need a branch name")?;
    let branch_name = if branch.contains(run_id) {
        branch.to_owned()
    } else {
        format!("{branch}-{run_id}")
    };
    let base_branch = match &workspace.base_branch {
        Some(base) => base.clone(),
        None => default_base_branch(source_root)?,
    };
    Ok(Some(WorkspaceRecord {
        mode,
        path: home.join(root_dir(mode)).join(project_id).join(run_id),
        branch_name,
        base_branch: Some(base_branch),
        source_root: source_root.to_owned(),
        reused: false,
        created: false,
        #[cfg(unix)]
        removal_witness: None,
        #[cfg(unix)]
        stale_removal: None,
    }))
}

/// Commits the run's `preparing` phase with `record`, then creates the
/// workspace (unless reused) and repairs it. `cancel` is checked after the
/// commit and again between create and repair. A cancel leaves the `preparing`
/// record in place so cleanup stays durable.
#[cfg(unix)]
pub async fn prepare(
    agents: &NodeAgents,
    run_id: &str,
    record: &WorkspaceRecord,
    provider: &str,
    env: &RepairEnv<'_>,
    cancel: &(dyn Fn() -> bool + Sync),
) -> Result<()> {
    {
        let mut state = agents.state.lock().await;
        let run = state
            .runs
            .get_mut(run_id)
            .with_context(|| format!("run {run_id} is not accepted"))?;
        run.phase = RunPhase::Preparing;
        run.workspace = Some(record.clone());
        state.commit(&agents.home, &agents.changed)?;
    }
    checkpoint(cancel, "before create")?;
    if !record.reused {
        create(record).await?;
        mark_created(agents, run_id, record).await?;
    }
    checkpoint(cancel, "before repair")?;
    repair::repair(&record.source_root, &record.path, provider, env).await
}

/// Records in the run's state that its create made the tree, so a removal may retire it.
#[cfg(unix)]
async fn mark_created(agents: &NodeAgents, run_id: &str, planned: &WorkspaceRecord) -> Result<()> {
    let mut observed = planned.clone();
    observe_created(&mut observed).await;
    let mut state = agents.state.lock().await;
    let run = state
        .runs
        .get_mut(run_id)
        .with_context(|| format!("run {run_id} is not accepted"))?;
    let workspace = run
        .workspace
        .as_mut()
        .context("run has no workspace to mark created")?;
    ensure!(workspace == planned, "workspace changed during creation");
    let proven = observed.removal_witness.is_some();
    *workspace = observed;
    state.commit(&agents.home, &agents.changed)?;
    ensure!(
        !crate::periodic::natives::checkout_isolation_active() || proven,
        "created workspace could not be verified for retirement"
    );
    Ok(())
}

#[cfg(unix)]
pub(crate) async fn observe_created(record: &mut WorkspaceRecord) {
    record.created = true;
    let planned = record.clone();
    record.removal_witness = tokio::task::spawn_blocking(move || {
        let kind = match planned.mode {
            WorkspaceMode::Worktree => checkout_admission::Kind::Worktree,
            WorkspaceMode::Clone => checkout_admission::Kind::Clone,
        };
        checkout_admission::removal::Witness::observe(
            kind,
            &planned.path,
            &planned.source_root,
            Some(&planned.branch_name),
            planned.base_branch.as_deref(),
        )
        .ok()
    })
    .await
    .ok()
    .flatten();
}

#[cfg(unix)]
fn checkpoint(cancel: &(dyn Fn() -> bool + Sync), step: &str) -> Result<()> {
    ensure!(!cancel(), "preparation cancelled {step}");
    Ok(())
}

/// Removes a workspace and its branch. A missing path or branch counts as removed.
pub async fn remove(record: &WorkspaceRecord) -> Result<()> {
    remove_with_check(record, || true).await
}

pub(crate) async fn remove_with_check(
    record: &WorkspaceRecord,
    check: impl Fn() -> bool + Send + 'static,
) -> Result<()> {
    #[cfg(unix)]
    let stale_intent = record.stale_removal.is_some();
    #[cfg(not(unix))]
    let stale_intent = false;
    if !record.created && !stale_intent {
        return Ok(());
    }
    // Held for the whole removal, so a deletion of the same tree in Python reads it as busy and
    // never as half-removed. A busy lock keeps the caller's record for a later retry.
    let _lock = RemovalLock::acquire(&record.path)?.with_context(|| {
        format!(
            "removal of {} is already in progress",
            record.path.display()
        )
    })?;
    remove_owned(record, check).await
}

/// Tries every pending removal and deletes each record whose removal succeeds.
/// A failed removal is retained for the next call, not returned as an error.
pub async fn retry_removals(agents: &NodeAgents) -> Result<()> {
    let pending: Vec<(String, WorkspaceRecord)> = agents
        .state
        .lock()
        .await
        .removals
        .iter()
        .map(|(run_id, record)| (run_id.clone(), record.clone()))
        .collect();
    let mut removed = Vec::new();
    for (run_id, record) in pending {
        match remove_with_check(&record, pending_authority(agents, &run_id, &record)).await {
            Ok(()) => removed.push((run_id, record)),
            Err(error) => {
                tracing::warn!(
                    target: "gobby.nodes.agents",
                    "gdaemon node: keeping removal record for run {run_id}: {error:#}"
                );
            }
        }
    }
    retire_completed_removals(agents, removed).await
}

/// Resume a command only when it names an existing, durably admitted stale removal.
#[cfg(unix)]
pub(super) async fn resume_stale_removal(
    agents: &std::sync::Arc<NodeAgents>,
    payload: &crate::node_commands::RemovePayload,
) -> Option<Result<()>> {
    let project = uuid::Uuid::parse_str(&payload.project_id).ok()?;
    let path = Path::new(&payload.path);
    if !path.is_absolute() {
        return None;
    }
    let parent = path.parent()?.to_path_buf();
    let home = agents.home.clone();
    let root = root_dir(payload.mode);
    let owned =
        tokio::task::spawn_blocking(move || match (parent.canonicalize(), home.canonicalize()) {
            (Ok(parent), Ok(home)) => parent == home.join(root).join(project.to_string()),
            _ => false,
        })
        .await
        .ok()?;
    if !owned {
        return None;
    }

    let (id, record) = {
        let state = agents.state.lock().await;
        let mut matches = state.removals.iter().filter(|(_, record)| {
            record.stale_removal.is_some()
                && record.mode == payload.mode
                && record.path == path
                && record.source_root == Path::new(&payload.source_root)
                && record.branch_name == payload.branch_name
        });
        let (id, record) = matches.next()?;
        if matches.next().is_some() {
            return Some(Err(anyhow::anyhow!("ambiguous pending worktree removal")));
        }
        (id.clone(), record.clone())
    };
    if let Err(error) = remove_with_check(&record, pending_authority(agents, &id, &record)).await {
        return Some(Err(error));
    }
    Some(retire_completed_removals(agents, [(id, record)]).await)
}

fn pending_authority(
    agents: &NodeAgents,
    id: &str,
    record: &WorkspaceRecord,
) -> impl Fn() -> bool + Send + 'static {
    let state = std::sync::Arc::clone(&agents.state);
    let id = id.to_owned();
    let record = record.clone();
    move || {
        state
            .try_lock()
            .is_ok_and(|state| state.removals.get(&id) == Some(&record))
    }
}

async fn retire_completed_removals(
    agents: &NodeAgents,
    completed: impl IntoIterator<Item = (String, WorkspaceRecord)>,
) -> Result<()> {
    let mut state = agents.state.lock().await;
    let mut matching = completed
        .into_iter()
        .filter_map(|(id, record)| (state.removals.get(&id) == Some(&record)).then_some(id));
    let Some(first) = matching.next() else {
        return Ok(());
    };
    let mut next = state.clone();
    for id in std::iter::once(first).chain(matching) {
        next.removals.remove(&id);
    }
    next.commit(&agents.home, &agents.changed)?;
    *state = next;
    Ok(())
}

fn existing_record(
    project_id: &str,
    source_root: &Path,
    workspace: &SpawnWorkspace,
    home: &Path,
) -> Result<WorkspaceRecord> {
    let Some(given) = workspace.path.as_deref() else {
        ensure_component("project id", project_id)?;
        anyhow::bail!("an existing workspace needs its path");
    };
    let (mode, path) = owned_workspace_path(project_id, Path::new(given), home)?;
    Ok(WorkspaceRecord {
        mode,
        path,
        branch_name: workspace
            .branch_name
            .clone()
            .context("an existing workspace needs its branch name")?,
        base_branch: None,
        source_root: source_root.to_owned(),
        reused: true,
        created: false,
        #[cfg(unix)]
        removal_witness: None,
        #[cfg(unix)]
        stale_removal: None,
    })
}

/// Resolve an existing directory directly beneath one of this project's managed workspace roots.
pub(super) fn owned_workspace_path(
    project_id: &str,
    given: &Path,
    home: &Path,
) -> Result<(WorkspaceMode, PathBuf)> {
    ensure_component("project id", project_id)?;
    let path = fs::canonicalize(given).with_context(|| {
        format!(
            "existing workspace {} is missing or unreadable",
            given.display()
        )
    })?;
    ensure!(
        path.is_dir(),
        "existing workspace {} is not a directory",
        path.display()
    );
    let home = fs::canonicalize(home).context("canonicalize the gobby home")?;
    let parent = path.parent();
    let mode = [WorkspaceMode::Worktree, WorkspaceMode::Clone]
        .into_iter()
        .find(|mode| parent == Some(home.join(root_dir(*mode)).join(project_id).as_path()))
        .with_context(|| {
            format!(
                "existing workspace {} is outside this project's worktrees and clones",
                path.display()
            )
        })?;
    Ok((mode, path))
}

#[cfg(unix)]
pub(crate) async fn create(record: &WorkspaceRecord) -> Result<String> {
    create_for_retirement(
        record,
        crate::periodic::natives::checkout_isolation_active(),
    )
    .await
}

#[cfg(unix)]
async fn create_for_retirement(
    record: &WorkspaceRecord,
    retirement_active: bool,
) -> Result<String> {
    let git = DaemonGit::new();
    let base = record
        .base_branch
        .as_deref()
        .context("a new workspace needs a base branch")?;
    let commit = if retirement_active {
        let source = record.source_root.clone();
        let base = base.to_owned();
        tokio::task::spawn_blocking(move || {
            checkout_admission::removal::Witness::creation_base(&source, &base)
        })
        .await?
        .context("workspace source or local base cannot be verified for retirement")?
    } else {
        creation_git(
            &git,
            &record.source_root,
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("{base}^{{commit}}"),
            ],
        )
        .await
        .with_context(|| format!("base {base} does not resolve to a commit"))?
        .trim()
        .to_owned()
    };
    let parent = record
        .path
        .parent()
        .context("workspace path has no parent")?;
    fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    let path = path_str(&record.path)?;
    match record.mode {
        WorkspaceMode::Worktree => {
            creation_git(
                &git,
                &record.source_root,
                &[
                    "worktree",
                    "add",
                    "-q",
                    "-b",
                    &record.branch_name,
                    path,
                    &commit,
                ],
            )
            .await?;
        }
        WorkspaceMode::Clone => {
            let source = path_str(&record.source_root)?;
            creation_git(&git, parent, &["clone", "-q", source, path]).await?;
            creation_git(
                &git,
                &record.path,
                &["checkout", "-q", "-b", &record.branch_name, &commit],
            )
            .await?;
        }
    }
    Ok(commit)
}

#[cfg(unix)]
async fn creation_git(git: &DaemonGit, dir: &Path, args: &[&str]) -> Result<String> {
    // The Git runner owns the child group and kills it at the operation deadline.
    match git
        .run(GitRequest::new(
            dir,
            args.iter().copied(),
            super::commands::PREPARE_TIMEOUT,
        ))
        .await
    {
        GitOutcome::Exited {
            code: 0, stdout, ..
        } => Ok(String::from_utf8_lossy(&stdout).into_owned()),
        GitOutcome::TimedOut { .. } => anyhow::bail!("agent workspace Git operation timed out"),
        _ => anyhow::bail!("agent workspace Git operation failed"),
    }
}

#[cfg(unix)]
async fn remove_owned(
    record: &WorkspaceRecord,
    check: impl Fn() -> bool + Send + 'static,
) -> Result<()> {
    let record = record.clone();
    tokio::task::spawn_blocking(move || {
        use gobby_core::git_child::run_git_for_local_removal;

        if let Some(intent) = &record.stale_removal {
            ensure!(
                record.mode == WorkspaceMode::Worktree,
                "stale removal requires a worktree"
            );
            let witness = record
                .removal_witness
                .as_ref()
                .context("checkout removal proof is missing")?;
            return intent
                .finish(witness, &record.path, &record.source_root, check)
                .map_err(|error| {
                    anyhow::anyhow!("stale worktree removal could not finish: {error:?}")
                });
        }

        let present = match record.path.symlink_metadata() {
            Ok(_) => true,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => return Err(error.into()),
        };
        let Some(witness) = &record.removal_witness else {
            if !present
                && (record.mode == WorkspaceMode::Clone
                    || legacy_worktree_removed(
                        &record.path,
                        &record.source_root,
                        &record.branch_name,
                    )
                    .unwrap_or(false))
            {
                return Ok(());
            }
            anyhow::bail!("checkout removal proof is missing");
        };
        match record.mode {
            WorkspaceMode::Clone => {
                if present {
                    witness.check_present(
                        checkout_admission::Kind::Clone,
                        &record.path,
                        &record.source_root,
                    )?;
                    ensure!(check(), "checkout removal authority changed");
                    fs::remove_dir_all(&record.path)?;
                } else {
                    witness.check_source(&record.path, &record.source_root)?;
                }
            }
            WorkspaceMode::Worktree => {
                if present {
                    witness.check_present(
                        checkout_admission::Kind::Worktree,
                        &record.path,
                        &record.source_root,
                    )?;
                    ensure!(check(), "checkout removal authority changed");
                    let args = [
                        "worktree",
                        "remove",
                        "--force",
                        "--",
                        path_str(&record.path)?,
                    ]
                    .map(Into::into);
                    let output = run_git_for_local_removal(
                        &record.source_root,
                        &args,
                        Duration::from_secs(30),
                    )?;
                    ensure!(
                        output.status == GitExit::Code(0),
                        "checkout tree removal failed"
                    );
                }
                witness.delete_branch(&record.path, &record.source_root, check)?;
            }
        }
        Ok(())
    })
    .await?
}

#[cfg(not(unix))]
async fn remove_owned(
    _record: &WorkspaceRecord,
    _check: impl Fn() -> bool + Send + 'static,
) -> Result<()> {
    anyhow::bail!("checkout proof is unavailable on this platform")
}

fn root_dir(mode: WorkspaceMode) -> &'static str {
    match mode {
        WorkspaceMode::Worktree => "worktrees",
        WorkspaceMode::Clone => "clones",
    }
}

/// Rejects a value that would escape its root when joined into a workspace path.
fn ensure_component(what: &str, value: &str) -> Result<()> {
    let mut parts = Path::new(value).components();
    ensure!(
        matches!(parts.next(), Some(std::path::Component::Normal(_))) && parts.next().is_none(),
        "{what} {value:?} must be a single path component"
    );
    Ok(())
}

fn path_str(path: &Path) -> Result<&str> {
    path.to_str()
        .with_context(|| format!("path {} is not UTF-8", path.display()))
}

pub(super) async fn git_output(dir: &Path, args: &[&str]) -> Result<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .kill_on_drop(true)
        .output()
        .await
        .with_context(|| format!("run git {} in {}", args.join(" "), dir.display()))?;
    ensure!(
        output.status.success(),
        "git {} failed in {}: {}",
        args.join(" "),
        dir.display(),
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

pub(super) async fn git_succeeds(dir: &Path, args: &[&str]) -> Result<bool> {
    let status = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .status()
        .await
        .with_context(|| format!("run git {} in {}", args.join(" "), dir.display()))?;
    Ok(status.success())
}

fn default_base_branch(dir: &Path) -> Result<String> {
    let output = run_git(
        dir,
        &["rev-parse", "--abbrev-ref", "HEAD"].map(Into::into),
        None,
        Duration::from_secs(10),
    )
    .context("resolve the agent workspace's base branch")?;
    ensure!(
        output.status == GitExit::Code(0),
        "could not resolve the agent workspace's base branch"
    );
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

#[cfg(all(test, unix))]
mod tests;
