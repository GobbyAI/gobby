//! The daemon-owned checkout effects adapter.

use crate::{
    node_commands as wire,
    nodes::{
        HubNodes,
        agents::{
            removal_lock::RemovalLock,
            sandbox::{external_roots::canonical_external_write_roots, operator_bootstrap_path},
        },
    },
};
use gobby_agents::effects::{
    CheckoutRead, CheckoutReadReply, CheckoutStatus, CheckoutStatusRequest, DeliveryStage,
    EffectFailure, InspectedCheckout, LocalCheckoutInspection, LocalRemovalSurface,
    LocalRemoveOutcome, LocalWorkspaceRemove, MachineEffects, MergeOutcome, PreparedLocalRemoval,
    RemoveOutcome, WorkspaceMerge, WorkspaceMode, WorkspaceRemove,
};
use gobby_core::{
    git_child::{GitExit, GitOutput, run_git_for_local_removal_with_input},
    postgres_pool::Pool,
    route_family::BoxFut,
};
use serde_json::json;
use std::{
    fs,
    path::{Component, Path, PathBuf},
    process::{Command, Output},
    sync::Arc,
    time::{Duration, Instant},
};
use uuid::Uuid;

#[path = "agent_effects/adoption.rs"]
mod adoption;
#[path = "agent_effects/expiry_safety.rs"]
mod expiry_safety;
#[cfg(unix)]
mod retirement;

#[cfg(all(test, unix))]
pub(crate) fn retire_worktree_at_branch_step(
    home: &Path,
    request: &LocalWorkspaceRemove,
    pool: Arc<Pool>,
    after_admission: impl FnOnce() -> anyhow::Result<()>,
) -> anyhow::Result<LocalRemoveOutcome> {
    let _lock = RemovalLock::acquire(&request.path)?
        .ok_or_else(|| anyhow::anyhow!("fixture checkout removal lock was busy"))?;
    let guard = retirement::Guard::begin(home, request, pool)
        .map_err(|outcome| anyhow::anyhow!("fixture admission: {outcome:?}"))?
        .ok_or_else(|| anyhow::anyhow!("fixture requires a retirement receipt"))?;
    after_admission()?;
    Ok(match guard.finish_worktree() {
        Ok(()) => LocalRemoveOutcome::Removed,
        Err(outcome) => outcome,
    })
}

#[path = "agent_effects/cargo_target.rs"]
pub(crate) mod cargo_target;

#[path = "agent_effects/checkout_read.rs"]
mod checkout_read;

/// Uses the same hub node registry as the listener and the same local per-tree lock as the node.
pub struct AgentEffects {
    home: PathBuf,
    nodes: Option<Arc<HubNodes>>,
    pool: Arc<Pool>,
}
impl AgentEffects {
    pub fn new(home: PathBuf, nodes: Option<Arc<HubNodes>>, pool: Arc<Pool>) -> Self {
        Self { home, nodes, pool }
    }
}
fn failure(code: &str, stage: Option<DeliveryStage>) -> EffectFailure {
    EffectFailure {
        code: code.into(),
        stage,
    }
}
impl MachineEffects for AgentEffects {
    fn workspace_remove(
        &self,
        machine: Uuid,
        request: WorkspaceRemove,
    ) -> BoxFut<'_, Result<RemoveOutcome, EffectFailure>> {
        Box::pin(async move {
            let sender = self
                .nodes
                .as_ref()
                .and_then(|nodes| nodes.registry.command_sender(machine))
                .ok_or_else(|| failure("node_offline", Some(DeliveryStage::None)))?;
            let id = Uuid::new_v4();
            let mode = match request.mode {
                WorkspaceMode::Worktree => "worktree",
                WorkspaceMode::Clone => "clone",
            };
            let frame: wire::CommandFrame = serde_json::from_value(json!({"type":"command","v":wire::CONTRACT_VERSION,"request_id":id,"command":"workspace.remove","payload":{"project_id":request.project_id,"mode":mode,"path":request.path,"branch_name":request.branch_name,"source_root":request.source_root,"force":request.force,"force_delete_branch":request.force_delete_branch,"merged_into":request.merged_into}})).map_err(|_| failure("invalid_request", Some(DeliveryStage::None)))?;
            match tokio::time::timeout(Duration::from_secs(30), sender.request(id, frame)).await {
                Ok(Some(wire::ReplyFrame::Ok(reply))) => match reply.result {
                    wire::ReplyResult::Remove(result) => Ok(match result.outcome {
                        wire::RemoveOutcome::Removed => RemoveOutcome::Removed,
                        wire::RemoveOutcome::Dirty => RemoveOutcome::Dirty,
                        wire::RemoveOutcome::Unmerged => RemoveOutcome::Unmerged,
                        wire::RemoveOutcome::Busy => RemoveOutcome::Busy,
                    }),
                    _ => Err(failure("invalid_reply", None)),
                },
                Ok(Some(wire::ReplyFrame::Err(reply))) => Err(EffectFailure {
                    code: reply.error.code,
                    stage: reply.error.stage.map(|stage| match stage {
                        wire::Stage::None => DeliveryStage::None,
                        wire::Stage::Partial => DeliveryStage::Partial,
                    }),
                }),
                Ok(None) => Err(failure("channel_closed", None)),
                Err(_) => Err(failure("node_timeout", None)),
            }
        })
    }
    fn local_checkout_inspect(
        &self,
        request: LocalCheckoutInspection,
    ) -> BoxFut<'_, Result<InspectedCheckout, String>> {
        let home = self.home.clone();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || adoption::inspect(&home, &request))
                .await
                .map_err(|_| "checkout inspection worker failed".to_owned())?
        })
    }

    fn local_checkout_inspect_for_reconciliation(
        &self,
        request: LocalCheckoutInspection,
    ) -> BoxFut<'_, Result<InspectedCheckout, String>> {
        let home = self.home.clone();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                adoption::inspect_for_reconciliation(&home, &request)
            })
            .await
            .map_err(|_| "checkout inspection worker failed".to_owned())?
        })
    }

    fn local_external_write_roots(
        &self,
        requested: Vec<String>,
    ) -> BoxFut<'_, Result<Vec<String>, String>> {
        let gobby_home = self.home.clone();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                let home = std::env::var_os("HOME")
                    .map(PathBuf::from)
                    .filter(|path| path.is_absolute())
                    .ok_or("External write root validation requires an absolute HOME")?;
                let ambient = std::env::vars_os()
                    .filter_map(|(key, value)| {
                        Some((key.into_string().ok()?, value.into_string().ok()?))
                    })
                    .collect();
                let operator_bootstrap = operator_bootstrap_path()
                    .map_err(|error| format!("operator account lookup failed: {error}"))?;
                canonical_external_write_roots(
                    &requested,
                    &gobby_home,
                    &home,
                    &ambient,
                    operator_bootstrap.as_deref(),
                )
            })
            .await
            .map_err(|_| "external write root validation worker failed".to_owned())?
        })
    }

    fn local_checkout_removal_guard(&self, path: PathBuf) -> BoxFut<'_, Option<Box<dyn Send>>> {
        Box::pin(async move {
            tokio::task::spawn_blocking(move || RemovalLock::acquire(&path))
                .await
                .ok()?
                .ok()?
                .map(|guard| Box::new(guard) as Box<dyn Send>)
        })
    }

    fn local_workspace_remove(
        &self,
        request: LocalWorkspaceRemove,
    ) -> BoxFut<'_, LocalRemoveOutcome> {
        let home = self.home.clone();
        let pool = Arc::clone(&self.pool);
        Box::pin(run_local_removal(home, request, pool, |home, pool| {
            cargo_target::build_root(home, pool)
        }))
    }

    fn prepare_local_workspace_removal(&self) -> BoxFut<'_, Option<PreparedLocalRemoval>> {
        let home = self.home.clone();
        let configuration_home = home.clone();
        let pool = Arc::clone(&self.pool);
        Box::pin(async move {
            let configuration_pool = Arc::clone(&pool);
            let build_root = tokio::task::spawn_blocking(move || {
                cargo_target::build_root(&configuration_home, &configuration_pool)
            })
            .await
            .unwrap_or_else(|error| Err(error.into()));
            let remove: PreparedLocalRemoval = Box::new(move |request| {
                Box::pin(run_local_removal(home, request, pool, move |_, _| {
                    build_root
                }))
            });
            Some(remove)
        })
    }
    fn workspace_merge(
        &self,
        _machine: Uuid,
        _request: WorkspaceMerge,
    ) -> BoxFut<'_, Result<MergeOutcome, EffectFailure>> {
        // Checkpoint 3 binds the workspace merge rows.
        Box::pin(async { Err(failure("effect_not_bound", Some(DeliveryStage::None))) })
    }
    fn checkout_status(
        &self,
        _machine: Uuid,
        _request: CheckoutStatusRequest,
    ) -> BoxFut<'_, Result<CheckoutStatus, EffectFailure>> {
        // Checkpoint 3 binds checkout status rows.
        Box::pin(async { Err(failure("effect_not_bound", Some(DeliveryStage::None))) })
    }
    fn checkout_read(
        &self,
        machine: Uuid,
        request: CheckoutRead,
    ) -> BoxFut<'_, Result<CheckoutReadReply, EffectFailure>> {
        Box::pin(checkout_read::send(self.nodes.as_deref(), machine, request))
    }
}

fn refused(error: impl Into<String>, code: &str) -> LocalRemoveOutcome {
    LocalRemoveOutcome::Refused {
        error: error.into(),
        error_code: Some(code.into()),
        uncommitted_changes: false,
    }
}
fn dirty(mode: WorkspaceMode) -> LocalRemoveOutcome {
    LocalRemoveOutcome::Refused {
        error: format!(
            "{} has uncommitted changes. Use force=True to delete anyway.",
            if mode == WorkspaceMode::Worktree {
                "Worktree"
            } else {
                "Clone"
            }
        ),
        error_code: None,
        uncommitted_changes: true,
    }
}
fn incomplete(error: impl Into<String>, code: &str, git_deleted: bool) -> LocalRemoveOutcome {
    LocalRemoveOutcome::Incomplete {
        error: error.into(),
        error_code: code.into(),
        git_deleted,
    }
}
fn git(root: &Path, args: &[&str]) -> std::io::Result<Output> {
    Command::new("git")
        .current_dir(root)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
}
fn git_text(root: &Path, args: &[&str]) -> Option<String> {
    let result = git(root, args).ok()?;
    if result.status.success() {
        String::from_utf8(result.stdout).ok()
    } else {
        None
    }
}
async fn run_local_removal(
    home: PathBuf,
    request: LocalWorkspaceRemove,
    pool: Arc<Pool>,
    build_root: impl FnOnce(&Path, &Pool) -> anyhow::Result<PathBuf> + Send + 'static,
) -> LocalRemoveOutcome {
    tokio::task::spawn_blocking(move || remove_local(&home, &request, pool, build_root))
        .await
        .unwrap_or_else(|_| {
            incomplete(
                "checkout removal worker failed",
                "worktree_removal_incomplete",
                false,
            )
        })
}

fn remove_local(
    home: &Path,
    request: &LocalWorkspaceRemove,
    pool: Arc<Pool>,
    build_root: impl FnOnce(&Path, &Pool) -> anyhow::Result<PathBuf>,
) -> LocalRemoveOutcome {
    if request.surface == LocalRemovalSurface::MissingRegistry {
        if !matches!(request.path.symlink_metadata(), Err(error) if error.kind() == std::io::ErrorKind::NotFound)
        {
            return refused(
                "Checkout path is no longer absent",
                "checkout_cleanup_changed",
            );
        }
        if request.mode == WorkspaceMode::Worktree
            && !expiry_safety::recorded_branch_absent(
                request,
                Instant::now() + Duration::from_secs(15),
            )
        {
            return refused(
                "Cannot prove the recorded branch is absent from the source checkout",
                "worktree_cleanup_branch_unproven",
            );
        }
        return cleanup_targets(home, request, &pool, build_root);
    }
    if !RemovalLock::supported() {
        return refused(
            "Checkout removal requires a supported lock and file identity proof",
            "unsupported_platform",
        );
    }
    let kind = if request.mode == WorkspaceMode::Worktree {
        "worktrees"
    } else {
        "clones"
    };
    let root = home.join(kind);
    let Ok(relative) = request.path.strip_prefix(&root) else {
        return refused(
            "Checkout is outside the managed root",
            "checkout_path_invalid",
        );
    };
    if relative.components().count() < 2
        || !relative
            .components()
            .all(|c| matches!(c, Component::Normal(_)))
    {
        return refused("Invalid managed checkout path", "checkout_path_invalid");
    }
    // Validate existing ancestry and the checkout itself before consulting Git or taking the lock.
    let mut current = root.clone();
    for component in relative.components() {
        current.push(component);
        match fs::symlink_metadata(&current) {
            Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => (),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
            _ => return refused("Checkout path cannot be verified", "checkout_path_invalid"),
        }
    }
    if root.canonicalize().ok().as_deref() != Some(root.as_path()) {
        return refused("Managed root cannot be verified", "checkout_path_invalid");
    }
    let _lock = match RemovalLock::acquire(&request.path) {
        Ok(Some(lock)) => lock,
        Ok(None) => {
            return refused(
                "Checkout removal is already in progress",
                "worktree_removal_in_progress",
            );
        }
        Err(error) => return refused(error.to_string(), "worktree_removal_lock_failed"),
    };
    #[cfg(unix)]
    let guard = match retirement::Guard::begin(home, request, Arc::clone(&pool)) {
        Ok(guard) => guard,
        Err(outcome) => return outcome,
    };
    let expiry_surface = request.surface.requires_expiry_proof();
    #[cfg(unix)]
    let expiry = expiry_surface
        || guard
            .as_ref()
            .is_some_and(retirement::Guard::expires_checkout);
    #[cfg(not(unix))]
    let expiry = expiry_surface;
    let deadline = expiry.then(|| Instant::now() + Duration::from_secs(60));
    #[cfg(unix)]
    if request.surface == LocalRemovalSurface::Recovery
        && expiry
        && let Some(guard) = guard.as_ref()
        && matches!(request.path.symlink_metadata(), Err(error) if error.kind() == std::io::ErrorKind::NotFound)
    {
        return match guard.completed_expiry(request) {
            Ok(()) => cleanup_targets(home, request, &pool, build_root),
            Err(outcome) => outcome,
        };
    }
    // Admit the expiry Git view before running any ordinary Git command.
    if let Some(deadline) = deadline
        && expiry_safety::merge_proof(request, deadline).is_none()
    {
        return refused(
            "Cannot prove that all checkout work is saved and merged",
            "checkout_expiry_unproven",
        );
    }
    let outcome = if request.mode == WorkspaceMode::Clone {
        remove_clone(
            request,
            deadline,
            #[cfg(unix)]
            guard.as_ref(),
        )
    } else {
        remove_worktree(
            request,
            deadline,
            #[cfg(unix)]
            guard.as_ref(),
        )
    };
    if request.surface == LocalRemovalSurface::HourlyExpiry
        || !matches!(outcome, LocalRemoveOutcome::Removed)
    {
        return outcome;
    }
    #[cfg(unix)]
    if let Some(guard) = &guard
        && guard.before_target_cleanup().is_err()
    {
        return incomplete(
            "Checkout was removed before target cleanup could be verified",
            "worktree_removal_incomplete",
            true,
        );
    }
    cleanup_targets(home, request, &pool, build_root)
}

fn cleanup_targets(
    home: &Path,
    request: &LocalWorkspaceRemove,
    pool: &Pool,
    build_root: impl FnOnce(&Path, &Pool) -> anyhow::Result<PathBuf>,
) -> LocalRemoveOutcome {
    let cleanup_error = match build_root(home, pool) {
        Ok(build_root) => cargo_target::cleanup_checkout_cargo_target_dir(
            &build_root,
            &request.path,
            &request.project_id.to_string(),
        ),
        Err(error) => Some(format!("agent_build.build_root is invalid: {error}")),
    };
    if let Some(error) = cleanup_error {
        let prefix = if request.mode == WorkspaceMode::Clone {
            "Clone files were deleted, but Cargo target cleanup failed"
        } else {
            "Git worktree files were deleted, but Cargo target cleanup failed"
        };
        return incomplete(
            format!("{prefix}: {error}"),
            "cargo_target_cleanup_failed",
            true,
        );
    }
    LocalRemoveOutcome::Removed
}

fn remove_clone(
    request: &LocalWorkspaceRemove,
    deadline: Option<Instant>,
    #[cfg(unix)] guard: Option<&retirement::Guard>,
) -> LocalRemoveOutcome {
    if !request.path.exists() {
        return if deadline.is_some() {
            refused("Checkout path is absent", "checkout_expiry_unproven")
        } else {
            LocalRemoveOutcome::Removed
        };
    }
    let top = worktree_git(&request.path, &["rev-parse", "--show-toplevel"], deadline)
        .filter(|output| output.status == GitExit::Code(0))
        .and_then(|output| String::from_utf8(output.stdout).ok());
    if top.as_deref().map(str::trim).map(Path::new) != Some(request.path.as_path()) {
        return refused("Refusing to delete invalid clone", "invalid_clone_path");
    }
    if !request.force && request.surface != LocalRemovalSurface::HourlyExpiry {
        match git_text(&request.path, &["status", "--porcelain=v1", "-z"]) {
            Some(status) if status.is_empty() => (),
            Some(_) => return dirty(request.mode),
            None => {
                return refused(
                    "Cannot verify clone cleanliness",
                    "clone_status_unavailable",
                );
            }
        }
    }
    if let Some(deadline) = deadline
        && let Err(outcome) = expiry_removal_guard(request, deadline)
    {
        return outcome;
    }
    #[cfg(unix)]
    if let Some(guard) = guard
        && let Err(outcome) = guard.before_tree_effect()
    {
        return outcome;
    }
    match fs::remove_dir_all(&request.path) {
        Ok(()) => LocalRemoveOutcome::Removed,
        Err(error) => incomplete(error.to_string(), "clone_removal_incomplete", false),
    }
}

fn expiry_removal_guard(
    request: &LocalWorkspaceRemove,
    deadline: Instant,
) -> Result<expiry_safety::MergeProof, LocalRemoveOutcome> {
    let Some(proof) = expiry_safety::merge_proof(request, deadline) else {
        return Err(refused(
            "Cannot prove that all checkout work is saved and merged",
            "checkout_expiry_unproven",
        ));
    };
    if !expiry_safety::cwd_unoccupied(&request.path, deadline) {
        return Err(refused(
            "A live process is using the worktree",
            "worktree_in_use",
        ));
    }
    Ok(proof)
}

fn remove_worktree(
    request: &LocalWorkspaceRemove,
    expiry_deadline: Option<Instant>,
    #[cfg(unix)] guard: Option<&retirement::Guard>,
) -> LocalRemoveOutcome {
    #[cfg(unix)]
    let deadline =
        expiry_deadline.or_else(|| guard.map(|_| Instant::now() + Duration::from_secs(60)));
    #[cfg(not(unix))]
    let deadline = expiry_deadline;
    #[cfg(unix)]
    let retains_branch = guard.is_some_and(retirement::Guard::retains_branch);
    #[cfg(not(unix))]
    let retains_branch = false;
    #[cfg(unix)]
    let recover_partial_tree = request.surface == LocalRemovalSurface::Recovery
        && guard.is_some_and(|guard| !guard.retains_branch() && !guard.expires_checkout());
    #[cfg(not(unix))]
    let recover_partial_tree = false;
    let git = |root: &Path, args: &[&str]| worktree_git(root, args, deadline);
    let git_ok = |root: &Path, args: &[&str]| {
        git(root, args).is_some_and(|output| output.status == GitExit::Code(0))
    };
    let git_text = |root: &Path, args: &[&str]| {
        let output = git(root, args).filter(|output| output.status == GitExit::Code(0))?;
        String::from_utf8(output.stdout).ok()
    };
    let source = &request.source_root;
    if request.merged_into.is_some() && request.force_delete_branch {
        return refused(
            "merged_into requires branch deletion without force_delete_branch",
            "merged_into_requires_verified_branch_deletion",
        );
    }

    let Some(path) = request.path.to_str() else {
        return refused("Invalid checkout path", "checkout_path_invalid");
    };
    let Some(branch) = request.branch_name.as_deref() else {
        return refused(
            "Cannot verify a deletion target without its recorded source branch",
            if request.merged_into.is_some() {
                "merged_into_requires_source_branch"
            } else {
                "worktree_branch_mismatch"
            },
        );
    };
    let branch_ref = format!("refs/heads/{branch}");
    if !git_ok(source, &["check-ref-format", &branch_ref]) {
        return refused("Invalid recorded branch", "worktree_branch_mismatch");
    }
    let Some(registrations) = git_text(source, &["worktree", "list", "--porcelain", "-z"]) else {
        return refused(
            "Cannot verify worktree registrations",
            "worktree_status_unavailable",
        );
    };
    let registration = format!("worktree {path}");
    let registered = registrations
        .split("\0\0")
        .find(|entry| entry.split('\0').any(|field| field == registration));
    let exists = request.path.exists();
    if expiry_deadline.is_some() && !exists {
        return refused(
            "Checkout path is absent. Use ordinary worktree deletion to resolve a partially removed checkout.",
            "checkout_expiry_unproven",
        );
    }
    if expiry_deadline.is_some()
        && registered.is_some_and(|entry| {
            entry
                .split('\0')
                .any(|field| field == "locked" || field.starts_with("locked "))
        })
    {
        return refused("Worktree is locked", "worktree_locked");
    }
    if expiry_deadline.is_some()
        && (request.merged_into.is_none() || request.force || request.force_delete_branch)
    {
        return refused("Landing branch unavailable", "merge_target_unresolvable");
    }
    // Ruling b4b9a036 B: a clean detached HEAD is accepted only when a local landing branch is
    // named, force is off, git reports HEAD detached and the registration records it detached.
    let mut detached_head = None;
    if exists {
        let top = git_text(&request.path, &["rev-parse", "--show-toplevel"]);
        let top_matches =
            top.as_deref().map(str::trim).map(Path::new) == Some(request.path.as_path());
        let head = git(&request.path, &["symbolic-ref", "-q", "HEAD"]);
        if top_matches
            && request.merged_into.is_some()
            && !request.force
            && head
                .as_ref()
                .is_some_and(|result| result.status == GitExit::Code(1))
            && registered.is_some_and(|entry| entry.split('\0').any(|field| field == "detached"))
        {
            let Some(commit) = git_text(&request.path, &["rev-parse", "--verify", "HEAD^{commit}"])
            else {
                return refused(
                    "Worktree is not on its recorded branch",
                    "worktree_branch_mismatch",
                );
            };
            detached_head = Some(commit.trim().to_owned());
        } else if !top_matches
            || head
                .filter(|result| result.status == GitExit::Code(0))
                .and_then(|result| String::from_utf8(result.stdout).ok())
                .as_deref()
                .map(str::trim)
                != Some(branch_ref.as_str())
            || !registered.is_some_and(|entry| {
                entry
                    .split('\0')
                    .any(|field| field == format!("branch {branch_ref}"))
            })
        {
            return refused(
                "Worktree is not on its recorded branch",
                "worktree_branch_mismatch",
            );
        }
    } else if registered.is_some() {
        return refused(
            "Missing worktree registration remains",
            "worktree_removal_unverified",
        );
    }
    let branch_status =
        git(source, &["show-ref", "--verify", "--quiet", &branch_ref]).map(|output| output.status);
    if branch_status != Some(GitExit::Code(0)) {
        return if retains_branch
            || exists
            || (deadline.is_some() && branch_status != Some(GitExit::Code(1)))
        {
            refused("Recorded branch not found", "worktree_branch_mismatch")
        } else {
            LocalRemoveOutcome::Removed
        };
    }
    if !request.force_delete_branch {
        let Some(target) = request
            .merged_into
            .as_deref()
            .or(request.base_branch.as_deref())
        else {
            return refused("Landing branch unavailable", "merge_target_unresolvable");
        };
        if target.starts_with("origin/") || target.starts_with("refs/remotes/") {
            return refused(
                "Remote-style base branch cannot prove local merge state",
                "remote_base_branch_not_allowed",
            );
        }
        let target_ref = if target.starts_with("refs/") {
            target.to_owned()
        } else {
            format!("refs/heads/{target}")
        };
        if !target_ref.starts_with("refs/heads/") {
            return refused(
                "Merge target must be a local branch",
                "merge_target_requires_local_branch",
            );
        }
        if target_ref == branch_ref {
            return refused(
                "The branch being deleted cannot prove its own merge state",
                "merge_target_is_source_branch",
            );
        }
        if request.merged_into.is_some()
            && !git(source, &["symbolic-ref", "--quiet", &target_ref])
                .is_some_and(|result| result.status == GitExit::Code(1))
        {
            return refused(
                "Merge target must be a direct local branch ref",
                "merge_target_requires_direct_branch",
            );
        }

        if target_ref == branch_ref
            || !git_ok(source, &["check-ref-format", &target_ref])
            || !git_ok(source, &["show-ref", "--verify", "--quiet", &target_ref])
        {
            return refused("Landing branch unavailable", "merge_target_unresolvable");
        }
        match git(
            source,
            &["merge-base", "--is-ancestor", &branch_ref, &target_ref],
        ) {
            Some(output) if output.status == GitExit::Code(0) => (),
            Some(output) if output.status == GitExit::Code(1) => {
                return refused(
                    "Worktree branch is not merged",
                    if request.merged_into.is_some() {
                        "branch_not_merged_into_target"
                    } else {
                        "branch_not_merged_into_base"
                    },
                );
            }
            _ => return refused("Cannot verify merge state", "merge_state_unresolvable"),
        }
        if let Some(commit) = detached_head.as_deref() {
            match git(
                source,
                &["merge-base", "--is-ancestor", commit, &target_ref],
            ) {
                Some(output) if output.status == GitExit::Code(0) => (),
                Some(output) if output.status == GitExit::Code(1) => {
                    return refused(
                        "Worktree is not on its recorded branch",
                        "worktree_branch_mismatch",
                    );
                }
                _ => return refused("Cannot verify merge state", "merge_state_unresolvable"),
            }
        }
    } else if detached_head.is_some() {
        return refused(
            "Worktree is not on its recorded branch",
            "worktree_branch_mismatch",
        );
    }
    #[cfg(unix)]
    let mut generated = Vec::new();
    let mut force_tree = request.force;

    if exists && !request.force && request.surface != LocalRemovalSurface::HourlyExpiry {
        let Some(status) = git_text(
            &request.path,
            &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
        ) else {
            return refused(
                "Cannot verify worktree cleanliness",
                "worktree_status_unavailable",
            );
        };
        for entry in status.split('\0').filter(|line| !line.is_empty()) {
            if detached_head.is_some() {
                return dirty(request.mode);
            }
            if recover_partial_tree && (entry.starts_with(" D ") || entry.starts_with("D  ")) {
                force_tree = true;
                continue;
            }

            #[cfg(unix)]
            if recover_partial_tree
                && let Some(path) = entry.strip_prefix("?? ")
                && crate::tree_adoption::generated_status_path(
                    true,
                    path,
                    &request.path,
                    Some(source),
                )
            {
                generated.push(path.to_owned());
                continue;
            }
            return dirty(request.mode);
        }
    }
    #[cfg(unix)]
    for path in generated {
        if let Some(guard) = guard
            && let Err(outcome) = guard.before_tree_effect()
        {
            return outcome;
        }
        if let Err(error) = clear_generated(&request.path, Path::new(&path)) {
            return incomplete(
                error.to_string(),
                "worktree_generated_cleanup_failed",
                false,
            );
        }
    }
    let expiry_branch = if let Some(deadline) = expiry_deadline {
        match expiry_removal_guard(request, deadline) {
            Ok(expiry_safety::MergeProof(Some(proof))) => {
                if !proof.branch_available(source, Some(&registration), deadline) {
                    return refused(
                        "Cannot prove the branch is unused by other checkouts",
                        "worktree_branch_in_use",
                    );
                }
                Some((proof, deadline))
            }
            Ok(expiry_safety::MergeProof(None)) => {
                return refused(
                    "Worktree branch proof is unavailable",
                    "checkout_expiry_unproven",
                );
            }
            Err(outcome) => return outcome,
        }
    } else {
        None
    };
    if exists {
        #[cfg(unix)]
        if let Some(guard) = guard
            && let Err(outcome) = guard.before_tree_effect()
        {
            return outcome;
        }
        let mut args = vec!["worktree", "remove"];
        if force_tree {
            args.push("--force");
        }
        args.extend(["--", path]);
        if !git_ok(source, &args) {
            return incomplete(
                "Git worktree removal failed",
                "worktree_removal_incomplete",
                false,
            );
        }
    }
    if let Some((proof, deadline)) = expiry_branch {
        #[cfg(unix)]
        if let Some(guard) = guard
            && let Err(outcome) = guard.before_target_cleanup()
        {
            return outcome;
        }
        if let Err(outcome) = proof.remove(source, deadline) {
            return outcome;
        }
        return LocalRemoveOutcome::Removed;
    }
    #[cfg(unix)]
    if let Some(guard) = guard {
        return match guard.finish_worktree() {
            Ok(()) => LocalRemoveOutcome::Removed,
            Err(outcome) => outcome,
        };
    }
    if !git_ok(source, &["branch", "-D", "--", branch]) {
        return incomplete(
            "Git branch deletion failed",
            "worktree_removal_incomplete",
            false,
        );
    }
    let remaining = git_text(source, &["worktree", "list", "--porcelain", "-z"]);
    let branch_status =
        git(source, &["show-ref", "--verify", "--quiet", &branch_ref]).map(|output| output.status);
    let branch_absent = if deadline.is_some() {
        branch_status == Some(GitExit::Code(1))
    } else {
        branch_status != Some(GitExit::Code(0))
    };
    if request.path.exists()
        || remaining.is_none_or(|list| list.split('\0').any(|field| field == registration))
        || !branch_absent
    {
        return incomplete(
            "Git worktree removal could not be verified",
            "worktree_removal_unverified",
            false,
        );
    }
    LocalRemoveOutcome::Removed
}

fn worktree_git(root: &Path, args: &[&str], deadline: Option<Instant>) -> Option<GitOutput> {
    if let Some(deadline) = deadline {
        return removal_git(root, args, None, deadline);
    }
    let output = git(root, args).ok()?;
    Some(GitOutput {
        status: output
            .status
            .code()
            .map_or(GitExit::Signaled, GitExit::Code),
        stdout: output.stdout,
        stderr: output.stderr,
    })
}

fn removal_git(
    root: &Path,
    args: &[&str],
    stdin: Option<&[u8]>,
    deadline: Instant,
) -> Option<GitOutput> {
    let remaining = deadline.checked_duration_since(Instant::now())?;
    let args = args.iter().copied().map(Into::into).collect::<Vec<_>>();
    run_git_for_local_removal_with_input(root, &args, stdin, remaining.min(Duration::from_secs(30)))
        .ok()
}

/// Remove only the admitted relative entry, using no-follow directory descriptors for every
/// component. A directory entry is removed as a directory; every other entry is unlinked.
#[cfg(unix)]
fn clear_generated(root: &Path, relative: &Path) -> rustix::io::Result<()> {
    use rustix::fs::{Mode, OFlags, open, openat};
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut directory = open(root, flags, Mode::empty())?;
    let mut components = relative.components().peekable();
    while let Some(component) = components.next() {
        let Component::Normal(name) = component else {
            return Err(rustix::io::Errno::INVAL);
        };
        if components.peek().is_some() {
            directory = openat(&directory, name, flags, Mode::empty())?;
        } else {
            return clear_entry(&directory, name);
        }
    }
    Err(rustix::io::Errno::INVAL)
}

#[cfg(unix)]
fn clear_entry<P: rustix::path::Arg + Copy>(
    parent: &rustix::fd::OwnedFd,
    name: P,
) -> rustix::io::Result<()> {
    use rustix::{
        fs::{AtFlags, Dir, Mode, OFlags, openat, unlinkat},
        io::Errno,
    };
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    match openat(parent, name, flags, Mode::empty()) {
        Ok(directory) => {
            for entry in Dir::read_from(&directory)? {
                let entry = entry?;
                let child = entry.file_name();
                if matches!(child.to_bytes(), b"." | b"..") {
                    continue;
                }
                clear_entry(&directory, child)?;
            }
            unlinkat(parent, name, AtFlags::REMOVEDIR)
        }
        Err(Errno::NOENT) => Ok(()),
        Err(Errno::NOTDIR | Errno::LOOP) => match unlinkat(parent, name, AtFlags::empty()) {
            Ok(()) | Err(Errno::NOENT) => Ok(()),
            Err(error) => Err(error),
        },
        Err(error) => Err(error),
    }
}
