use std::fmt;
use std::future::Future;
use std::path::{Path, PathBuf};

use gobby_ingress::seams::HandlerError;
use gobby_workflows::event::{HookDecision, HookEvent, HookResponse};
use tokio::runtime::{Handle, RuntimeFlavor};
use uuid::Uuid;

pub mod setup;

/// Keep a blocking mutation with its owning task until the operation returns.
pub(crate) fn blocking<T>(work: impl FnOnce() -> T) -> T {
    match Handle::current().runtime_flavor() {
        RuntimeFlavor::CurrentThread => work(),
        _ => tokio::task::block_in_place(work),
    }
}

/// Scope from verified ingress facts.
#[derive(Clone, Copy)]
pub enum HookScope {
    Local { session_id: Option<Uuid> },
    Node,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CreateProject {
    pub repo: PathBuf,
    pub project_id: Option<Uuid>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PinnedBase {
    pub branch: String,
    pub commit: String,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Record {
    pub id: Uuid,
    pub project_id: Uuid,
    pub path: PathBuf,
    pub branch: String,
    pub base_branch: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BranchMode {
    Create,
    Reuse,
}

#[derive(Debug, PartialEq, Eq)]
pub struct CreateCheckout<'a> {
    pub project: &'a CreateProject,
    pub name: &'a str,
    pub path: &'a Path,
    pub base: &'a PinnedBase,
    pub mode: BranchMode,
}

#[derive(Debug, PartialEq, Eq)]
pub struct RemoveCheckout<'a> {
    pub repo: &'a Path,
    pub path: &'a Path,
    pub record: Option<&'a Record>,
    pub leaving_session: Option<Uuid>,
}

#[derive(Debug)]
pub struct WorktreeFailure(pub String);

impl fmt::Display for WorktreeFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for WorktreeFailure {}

pub(crate) type Effect<T> = Result<T, WorktreeFailure>;

/// Why a retry cannot recreate a branch whose checkout is still on disk.
pub(crate) const PRESERVED: &str = "Branch checkout is still present; registration was preserved";

/// The admitted delivery's facts that may let an exact retry recover a create: its spool key,
/// whether the spool's detached replay sent it, and the folder holding create witnesses.
#[derive(Clone, Copy, Debug)]
pub struct Recovery<'a> {
    pub spool_key: &'a str,
    pub detached_replay: bool,
    pub witnesses: &'a Path,
}

/// A step of a create that its witness records.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    Row,
    Setup,
    Pin,
}

/// A first run's change to its own witness.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WitnessUpdate {
    Done(Stage),
    /// The checkout was rolled back.
    Discard,
}

/// What a detached replay's recovery of a witnessed checkout did.
#[derive(Debug)]
pub enum Recovered {
    /// No witness authorizes it: the create answers as it would without one.
    Unwitnessed,
    /// A witness authorized it, then a check refused; nothing further was changed.
    Refused,
    /// The checkout is registered and every pending step ran.
    Completed,
    /// The pin failed; the row, the checkout and the witness stay for the next replay.
    PinFailed(WorktreeFailure),
}

pub trait WorktreePorts: Sync {
    fn scope(&self) -> HookScope;
    fn registry_enabled(&self) -> bool;
    fn resolve_create_project(
        &self,
        cwd: Option<&Path>,
    ) -> impl Future<Output = Effect<Option<CreateProject>>> + Send;
    fn select_base(
        &self,
        project: &CreateProject,
    ) -> impl Future<Output = Effect<PinnedBase>> + Send;
    fn find_branch(
        &self,
        project_id: Uuid,
        name: &str,
    ) -> impl Future<Output = Effect<Option<Record>>> + Send;
    fn checkout_exists(&self, record: &Record) -> impl Future<Output = bool> + Send;
    fn read_checkout_head(
        &self,
        project: &CreateProject,
        record: &Record,
    ) -> impl Future<Output = Effect<Option<String>>> + Send;
    fn cleanup_cargo(&self, record: &Record) -> impl Future<Output = Effect<()>> + Send;
    fn read_branch_tip(
        &self,
        project: &CreateProject,
        name: &str,
    ) -> impl Future<Output = Effect<Option<String>>> + Send;
    fn remove_missing_registration(
        &self,
        project: &CreateProject,
        name: &str,
        commit: &str,
    ) -> impl Future<Output = Effect<()>> + Send;
    fn create_path(&self, project: &CreateProject, name: &str) -> PathBuf;
    fn create_checkout(
        &self,
        request: &CreateCheckout<'_>,
    ) -> impl Future<Output = Effect<()>> + Send;
    fn delete_record(&self, id: Uuid) -> impl Future<Output = Effect<()>> + Send;
    fn create_record(
        &self,
        request: &CreateCheckout<'_>,
        project_id: Uuid,
    ) -> impl Future<Output = Effect<Uuid>> + Send;
    fn replace_record(
        &self,
        request: &CreateCheckout<'_>,
        existing: Option<&Record>,
        project_id: Uuid,
    ) -> impl Future<Output = Effect<Uuid>> + Send {
        async move {
            if let Some(record) = existing {
                self.delete_record(record.id).await?;
            }
            self.create_record(request, project_id).await
        }
    }
    fn copy_project_metadata(
        &self,
        request: &CreateCheckout<'_>,
    ) -> impl Future<Output = Effect<()>> + Send;
    fn install_provider_hooks(&self, path: &Path) -> impl Future<Output = Effect<()>> + Send;
    fn pin_index(&self, path: &Path) -> impl Future<Output = Effect<()>> + Send;
    fn rollback_checkout(
        &self,
        request: &CreateCheckout<'_>,
    ) -> impl Future<Output = Effect<()>> + Send;
    fn find_repo(&self, path: &Path) -> impl Future<Output = Option<PathBuf>> + Send;
    fn owned_elsewhere(&self, path: &Path) -> impl Future<Output = Effect<bool>> + Send;
    fn find_path(&self, path: &Path) -> impl Future<Output = Effect<Option<Record>>> + Send;
    fn probe_deleted(
        &self,
        repo: &Path,
        record: &Record,
    ) -> impl Future<Output = Effect<bool>> + Send;
    fn occupied(
        &self,
        path: &Path,
        record_id: Option<Uuid>,
        leaving_session: Option<Uuid>,
    ) -> impl Future<Output = Effect<bool>> + Send;
    /// Verify local identity, repository and occupancy at the effect boundary.
    fn remove_checkout(
        &self,
        request: &RemoveCheckout<'_>,
    ) -> impl Future<Output = Effect<()>> + Send;
    /// Own the whole removal, including registry finalization, when admission is active.
    fn remove_via_admission(
        &self,
        _request: &RemoveCheckout<'_>,
    ) -> impl Future<Output = Option<Effect<()>>> + Send {
        std::future::ready(None)
    }
    /// Wait for an in-flight checkout operation before a detached retry inspects its state.
    fn wait_for_checkout(
        &self,
        _project: &CreateProject,
        _name: &str,
    ) -> impl Future<Output = Effect<()>> + Send {
        std::future::ready(Ok(()))
    }

    /// Create the checkout, publishing a recovery witness for a keyed delivery.
    fn create_witnessed_checkout(
        &self,
        request: &CreateCheckout<'_>,
        _recovery: Option<&Recovery<'_>>,
    ) -> impl Future<Output = Effect<()>> + Send {
        self.create_checkout(request)
    }
    /// Record a first run's step on its witness; failures are only logged.
    fn record_witness(
        &self,
        _request: &CreateCheckout<'_>,
        _recovery: &Recovery<'_>,
        _update: WitnessUpdate,
    ) -> impl Future<Output = ()> + Send {
        async {}
    }
    /// Register a witnessed rowless checkout for its detached replay, then run its pending
    /// setup and pin.
    fn adopt_partial(
        &self,
        _request: &CreateCheckout<'_>,
        _recovery: &Recovery<'_>,
    ) -> impl Future<Output = Recovered> + Send {
        async { Recovered::Unwitnessed }
    }
    /// Run the pending setup and pin of a registered, witnessed checkout whose reply was lost.
    fn continue_registered(
        &self,
        _request: &CreateCheckout<'_>,
        _record: &Record,
        _recovery: &Recovery<'_>,
    ) -> impl Future<Output = Recovered> + Send {
        async { Recovered::Unwitnessed }
    }
}

pub async fn worktree_create(
    event: &mut HookEvent,
    ports: &impl WorktreePorts,
) -> Result<HookResponse, HandlerError> {
    worktree_create_recovering(event, ports, None).await
}

/// [`worktree_create`] for an admitted delivery whose `recovery` facts may let an exact retry
/// adopt or complete the checkout its first run left.
pub async fn worktree_create_recovering(
    event: &mut HookEvent,
    ports: &impl WorktreePorts,
    recovery: Option<&Recovery<'_>>,
) -> Result<HookResponse, HandlerError> {
    if matches!(ports.scope(), HookScope::Node) {
        return Ok(HookResponse::default());
    }
    let Some(name) = event_string(event, "name") else {
        tracing::warn!(target: "gobby.hooks", "WORKTREE_CREATE missing worktree name");
        return Ok(HookResponse::default());
    };
    let project = match ports
        .resolve_create_project(event.cwd.as_deref().map(Path::new))
        .await
    {
        Ok(Some(project)) => project,
        Ok(None) => {
            tracing::warn!(target: "gobby.hooks", "WORKTREE_CREATE project unavailable");
            return Ok(HookResponse::default());
        }
        Err(error) => {
            tracing::warn!(target: "gobby.hooks", %error, "WORKTREE_CREATE project resolution failed");
            return Ok(HookResponse::default());
        }
    };
    if recovery.is_some_and(|recovery| recovery.detached_replay) {
        ports
            .wait_for_checkout(&project, name)
            .await
            .map_err(|WorktreeFailure(message)| HandlerError::Handler { message })?;
    }
    let base = match ports.select_base(&project).await {
        Ok(base) => base,
        Err(error) => return Ok(block(format!("Cannot create branch '{name}': {error}"))),
    };
    let project_id = if ports.registry_enabled() {
        project.project_id
    } else {
        None
    };
    let existing = match project_id {
        // Python lets this failure out of the hook, so nothing is created.
        Some(id) => ports
            .find_branch(id, name)
            .await
            .map_err(|WorktreeFailure(message)| HandlerError::Handler { message })?,
        None => None,
    };
    // Recovery binds a registered row, so it needs the registry.
    let recovery = recovery.filter(|_| project_id.is_some());
    if let Some(record) = &existing {
        if ports.checkout_exists(record).await {
            return Ok(match ports.read_checkout_head(&project, record).await {
                Ok(Some(head)) if head == base.commit => {
                    if let Some(recovery) = recovery {
                        let path = ports.create_path(&project, name);
                        let request = reuse(&project, name, &path, &base);
                        if let Recovered::PinFailed(error) =
                            ports.continue_registered(&request, record, recovery).await
                        {
                            return Ok(block(format!(
                                "Cannot pin code index for '{name}': {error}"
                            )));
                        }
                    }
                    tracing::info!(target: "gobby.hooks", "WORKTREE_CREATE reused existing checkout");
                    checkout_response(&record.path)
                }
                Ok(_) => block(format!(
                    "Existing worktree '{name}' differs from selected commit; preserving it. Continue in that worktree directly, or choose a new worktree name."
                )),
                Err(error) => block(format!("Cannot inspect worktree '{name}': {error}")),
            });
        }
        if let Err(error) = ports.cleanup_cargo(record).await {
            tracing::warn!(target: "gobby.hooks", %error, "WORKTREE_CREATE retained stale record after Cargo target cleanup failure");
            return Ok(block(format!("Cannot recreate branch '{name}': {error}")));
        }
    }

    let mode = match ports.read_branch_tip(&project, name).await {
        Ok(None) => BranchMode::Create,
        Ok(Some(tip)) if tip == base.commit => {
            if existing.is_none()
                && let Some(recovery) = recovery
            {
                let path = ports.create_path(&project, name);
                let request = reuse(&project, name, &path, &base);
                match ports.adopt_partial(&request, recovery).await {
                    Recovered::Unwitnessed => {}
                    Recovered::Refused => {
                        return Ok(block(format!(
                            "Cannot recreate branch '{name}': {PRESERVED}"
                        )));
                    }
                    Recovered::Completed => {
                        tracing::info!(target: "gobby.hooks", "WORKTREE_CREATE registered its partial checkout");
                        return Ok(checkout_response(&path));
                    }
                    Recovered::PinFailed(error) => {
                        return Ok(block(format!(
                            "Cannot pin code index for '{name}': {error}"
                        )));
                    }
                }
            }
            if let Err(error) = ports
                .remove_missing_registration(&project, name, &base.commit)
                .await
            {
                return Ok(block(format!("Cannot recreate branch '{name}': {error}")));
            }
            BranchMode::Reuse
        }
        Ok(Some(_)) => {
            return Ok(block(format!(
                "Cannot create branch '{name}': Existing branch '{name}' differs from selected commit {}; refusing reuse",
                base.commit
            )));
        }
        Err(error) => return Ok(block(format!("Cannot create branch '{name}': {error}"))),
    };
    let path = ports.create_path(&project, name);
    let request = CreateCheckout {
        project: &project,
        name,
        path: &path,
        base: &base,
        mode,
    };
    if let Err(error) = ports.create_witnessed_checkout(&request, recovery).await {
        tracing::warn!(target: "gobby.hooks", %error, "WORKTREE_CREATE failed");
        return Ok(block(format!("Cannot create branch '{name}': {error}")));
    }
    let witness = async |update| {
        if let Some(recovery) = recovery {
            ports.record_witness(&request, recovery, update).await;
        }
    };

    let record = if let Some(id) = project_id {
        match register_checkout(ports, &request, existing.as_ref(), id).await {
            Ok(id) => {
                witness(WitnessUpdate::Done(Stage::Row)).await;
                Some(id)
            }
            Err(error) => {
                tracing::warn!(target: "gobby.hooks", %error, "WORKTREE_CREATE record creation failed");
                None
            }
        }
    } else {
        None
    };
    let setup = match ports.copy_project_metadata(&request).await {
        Ok(()) => ports.install_provider_hooks(&path).await,
        Err(error) => Err(error),
    };
    match setup {
        Ok(()) => witness(WitnessUpdate::Done(Stage::Setup)).await,
        Err(error) => {
            tracing::warn!(target: "gobby.hooks", %error, "WORKTREE_CREATE post-setup failed");
        }
    }

    if let Err(error) = ports.pin_index(&path).await {
        match ports.rollback_checkout(&request).await {
            Ok(()) => witness(WitnessUpdate::Discard).await,
            Err(rollback_error) => {
                tracing::warn!(target: "gobby.hooks", %rollback_error, "WORKTREE_CREATE Git rollback after index pin failure was incomplete");
            }
        }
        if let Some(id) = record
            && let Err(cleanup_error) = ports.delete_record(id).await
        {
            tracing::warn!(target: "gobby.hooks", %cleanup_error, "WORKTREE_CREATE record cleanup after index pin failure failed");
        }
        return Ok(block(format!(
            "Cannot pin code index for '{name}': {error}"
        )));
    }

    witness(WitnessUpdate::Done(Stage::Pin)).await;
    tracing::info!(target: "gobby.hooks", "WORKTREE_CREATE created checkout");
    Ok(checkout_response(&path))
}

pub async fn worktree_remove(
    event: &mut HookEvent,
    ports: &impl WorktreePorts,
) -> Result<HookResponse, HandlerError> {
    let HookScope::Local { session_id } = ports.scope() else {
        return Ok(HookResponse::default());
    };
    let Some(path) = event_string(event, "worktree_path").map(Path::new) else {
        tracing::warn!(target: "gobby.hooks", "WORKTREE_REMOVE missing worktree_path");
        return Ok(HookResponse::default());
    };
    let cwd = event
        .cwd
        .as_deref()
        .filter(|value| !value.is_empty())
        .map(Path::new);
    let repo = match ports.find_repo(path).await {
        Some(repo) => repo,
        None => match cwd {
            Some(cwd) => ports
                .find_repo(cwd)
                .await
                .unwrap_or_else(|| cwd.to_path_buf()),
            None => path.to_path_buf(),
        },
    };

    let registry = ports.registry_enabled();
    let (existing, lookup_succeeded) = if registry {
        let lookup = match ports.owned_elsewhere(path).await {
            Ok(true) => {
                tracing::warn!(target: "gobby.hooks", "WORKTREE_REMOVE refused path owned by another machine");
                return Ok(HookResponse::default());
            }
            Ok(false) => ports.find_path(path).await,
            Err(error) => Err(error),
        };
        match lookup {
            Ok(record) => (record, true),
            Err(error) => {
                tracing::warn!(target: "gobby.hooks", %error, "WORKTREE_REMOVE record lookup failed");
                (None, false)
            }
        }
    } else {
        (None, true)
    };

    let request = RemoveCheckout {
        repo: &repo,
        path,
        record: existing.as_ref(),
        leaving_session: session_id,
    };
    match remove_checkout(ports, &request, registry).await {
        Ok(true) if lookup_succeeded => {
            tracing::info!(target: "gobby.hooks", "WORKTREE_REMOVE removed checkout")
        }
        Ok(_) => {}
        Err(error) => {
            tracing::warn!(target: "gobby.hooks", %error, "WORKTREE_REMOVE cleanup failed")
        }
    }
    Ok(HookResponse::default())
}

fn event_string<'a>(event: &'a HookEvent, key: &str) -> Option<&'a str> {
    event
        .data
        .get(key)?
        .as_str()
        .filter(|value| !value.trim().is_empty())
}

fn block(reason: String) -> HookResponse {
    HookResponse {
        decision: HookDecision::Block,
        reason: Some(reason),
        ..HookResponse::default()
    }
}

fn checkout_response(path: &Path) -> HookResponse {
    HookResponse {
        worktree_path: Some(path.to_string_lossy().into_owned()),
        ..HookResponse::default()
    }
}

/// The request that re-reads the existing branch's checkout at `path`.
fn reuse<'a>(
    project: &'a CreateProject,
    name: &'a str,
    path: &'a Path,
    base: &'a PinnedBase,
) -> CreateCheckout<'a> {
    CreateCheckout {
        project,
        name,
        path,
        base,
        mode: BranchMode::Reuse,
    }
}

async fn register_checkout(
    ports: &impl WorktreePorts,
    request: &CreateCheckout<'_>,
    existing: Option<&Record>,
    project_id: Uuid,
) -> Effect<Uuid> {
    ports.replace_record(request, existing, project_id).await
}

async fn remove_checkout(
    ports: &impl WorktreePorts,
    request: &RemoveCheckout<'_>,
    registry: bool,
) -> Effect<bool> {
    if let Some(result) = ports.remove_via_admission(request).await {
        return result.map(|()| true);
    }
    let already_deleted = match request.record {
        Some(record) => ports.probe_deleted(request.repo, record).await?,
        None => false,
    };
    if !already_deleted {
        if registry
            && ports
                .occupied(
                    request.path,
                    request.record.map(|record| record.id),
                    request.leaving_session,
                )
                .await?
        {
            tracing::warn!(target: "gobby.hooks", "WORKTREE_REMOVE refused occupied checkout");
            return Ok(false);
        }
        ports.remove_checkout(request).await?;
    }
    if let Some(record) = request.record {
        ports.cleanup_cargo(record).await?;
        ports.delete_record(record.id).await?;
    }
    Ok(true)
}

#[cfg(test)]
#[path = "worktree/tests.rs"]
mod tests;

#[path = "worktree/native.rs"]
pub mod native;
