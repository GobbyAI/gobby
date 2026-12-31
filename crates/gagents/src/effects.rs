//! The machine effects seam: what this crate asks of the machine that owns a checkout.
//!
//! Nothing implements [`MachineEffects`] yet. The remote checkout rows add its one
//! implementation, in gdaemon, which sends the node commands of
//! `docs/contracts/node-commands.md` (`workspace.merge`, `workspace.remove`,
//! `checkout.status`, `checkout.read`) through the node registry's command sender, with
//! each command's existing deadline. The types here carry those
//! payloads and results field for field, as the hub routes them in
//! `src/gobby/hub/remote_workspaces.py`. Expected refusals are outcomes; a node error reply
//! or an undeliverable command is an [`EffectFailure`]. Spawn, cancel, pane read and
//! terminal write join the trait with the agents rows.
//!
//! A checkout on this machine is removed through [`MachineEffects::local_workspace_remove`],
//! because the per-tree removal lock it shares with node-local removal lives in gdaemon.

use std::path::{Path, PathBuf};

use gobby_core::project_metadata::{self, MetadataRefusal};
use gobby_core::route_family::BoxFut;
#[cfg(unix)]
use gobby_core::{checkout_admission::removal::Reservation, postgres_pool::FenceCapture};
use uuid::Uuid;

/// The kind of workspace a merge or removal addresses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkspaceMode {
    /// A git worktree.
    Worktree,
    /// A full clone.
    Clone,
}

/// A `workspace.merge` payload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkspaceMerge {
    /// The project the workspace belongs to.
    pub project_id: String,
    /// The kind of workspace.
    pub mode: WorkspaceMode,
    /// The workspace on the owning machine.
    pub path: String,
    /// The workspace's branch.
    pub branch_name: String,
    /// The branch the merge lands on in `source_root`.
    pub target_branch: String,
    /// The owning machine's checkout the workspace branched from.
    pub source_root: String,
}

/// A `workspace.merge` result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MergeOutcome {
    /// The branch was merged.
    Merged {
        /// The merge commit.
        merge_sha: String,
        /// The target branch's head after the merge.
        target_head_sha: String,
    },
    /// The target already contained the branch.
    AlreadyMerged {
        /// The target branch's head.
        target_head_sha: String,
    },
    /// The merge conflicted.
    Conflict {
        /// The conflicted files.
        conflicted_files: Vec<String>,
    },
    /// The target checkout had uncommitted changes.
    TargetDirty {
        /// The dirty paths.
        dirty_paths: Vec<String>,
    },
    /// The workspace is held by another operation.
    Busy,
}

/// The surface a local removal answers, which selects its recorded reply wording.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LocalRemovalSurface {
    /// The MCP delete tools.
    Mcp,
    /// The HTTP delete routes.
    Http,
    /// The start-time recovery pass.
    Recovery,
    /// Unattended expiry, which requires proof that all local work is merged.
    HourlyExpiry,
    /// Explicit cleanup of expired worktrees, using the same deletion proof.
    ExpiredWorktree,
    /// Remove derived build targets for an already absent checkout.
    MissingRegistry,
}

impl LocalRemovalSurface {
    pub fn requires_expiry_proof(self) -> bool {
        matches!(self, Self::HourlyExpiry | Self::ExpiredWorktree)
    }
}

/// A removal of a checkout this machine owns.
#[derive(Clone, Debug)]
pub struct LocalWorkspaceRemove {
    /// The project the checkout belongs to.
    pub project_id: Uuid,
    /// Worktree or clone.
    pub mode: WorkspaceMode,
    /// The checkout's path.
    pub path: PathBuf,
    /// The checkout's branch, when it has one.
    pub branch_name: Option<String>,
    /// The repository the checkout came from.
    pub source_root: PathBuf,
    /// The branch the checkout was based on.
    pub base_branch: Option<String>,
    /// Remove despite uncommitted changes.
    pub force: bool,
    /// Delete the branch even when it is unmerged.
    pub force_delete_branch: bool,
    /// The branch the checkout was merged into, when recorded.
    pub merged_into: Option<String>,
    /// The surface the reply is shaped for.
    pub surface: LocalRemovalSurface,
    /// A live standalone session explicitly leaving its worktree through the hook.
    pub leaving_session: Option<Uuid>,
    /// Exact reservation to revalidate in the local effect runner.
    #[cfg(unix)]
    pub admission: Option<LocalRemovalAdmission>,
}

/// The committed checkout reservation and the lease that authorized the effect.
#[cfg(unix)]
#[derive(Clone)]
pub struct LocalRemovalAdmission {
    pub reservation: Reservation,
    pub authority: FenceCapture,
}

#[cfg(unix)]
impl std::fmt::Debug for LocalRemovalAdmission {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("LocalRemovalAdmission")
            .field("reservation", &self.reservation)
            .finish_non_exhaustive()
    }
}

/// The result of a local removal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LocalRemoveOutcome {
    /// The checkout is gone.
    Removed,
    /// Refused before removal started; the row returns to its prior status.
    Refused {
        /// The recorded error text.
        error: String,
        /// The recorded error code, when Python sends one.
        error_code: Option<String>,
        /// Whether the refusal was for uncommitted changes.
        uncommitted_changes: bool,
    },
    /// Removal started and did not finish; the row stays deleting.
    Incomplete {
        /// The recorded error text.
        error: String,
        /// The recorded error code.
        error_code: String,
        /// Whether the branch was already deleted.
        git_deleted: bool,
    },
}

/// A `workspace.remove` payload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkspaceRemove {
    /// The project the workspace belongs to.
    pub project_id: String,
    /// The kind of workspace.
    pub mode: WorkspaceMode,
    /// The workspace on the owning machine.
    pub path: String,
    /// The workspace's branch.
    pub branch_name: String,
    /// The owning machine's checkout the workspace branched from.
    pub source_root: String,
    /// Remove a dirty workspace.
    pub force: bool,
    /// Delete the branch even when unmerged.
    pub force_delete_branch: bool,
    /// The branch the workspace's branch must already be merged into, or `None` for any
    /// other local branch in `source_root`.
    pub merged_into: Option<String>,
}

/// A `workspace.remove` result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemoveOutcome {
    /// The workspace was removed.
    Removed,
    /// The workspace had uncommitted changes.
    Dirty,
    /// The branch was not merged.
    Unmerged,
    /// The workspace is held by another operation.
    Busy,
}

/// A `checkout.status` payload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckoutStatusRequest {
    /// The project the checkout belongs to.
    pub project_id: String,
    /// The owning machine's registered checkout.
    pub root_path: String,
}

/// A `checkout.status` result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckoutStatus {
    /// The current branch, or `None` on a detached HEAD.
    pub current_branch: Option<String>,
    /// The number of local branches.
    pub branch_count: u64,
    /// Commits ahead of the upstream, or `None` with no upstream.
    pub ahead: Option<u64>,
    /// Commits behind the upstream, or `None` with no upstream.
    pub behind: Option<u64>,
}

/// A `checkout.read` payload: one query run in `cwd`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckoutRead {
    /// The directory on the owning machine the query runs in.
    pub cwd: String,
    /// The query.
    pub query: CheckoutQuery,
}

/// The one query a `checkout.read` carries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CheckoutQuery {
    /// Read up to `read_limit` bytes of each path.
    Files {
        /// The paths, at most 1,000.
        paths: Vec<String>,
        /// The byte limit per file, or `None` for no data.
        read_limit: Option<u64>,
    },
    /// Run git with these arguments.
    Git {
        /// The git arguments.
        args: Vec<String>,
        /// Standard input, base64, or `None`.
        stdin: Option<String>,
        /// The deadline, from 1 to 600,000 milliseconds.
        timeout_ms: u64,
    },
}

/// A `checkout.read` result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckoutReadReply {
    /// The checkout root.
    pub root: String,
    /// The root's project marker id.
    pub project_id: String,
    /// The owning machine's canonical home directory.
    pub home: String,
    /// The owning machine's canonical temporary directory.
    pub temp_dir: String,
    /// The file entries of a files query.
    pub files: Option<Vec<FileEntry>>,
    /// The result of a git query.
    pub git: Option<GitResult>,
}

/// What a `checkout.read` path resolved to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntryKind {
    /// A regular file.
    File,
    /// A directory.
    Dir,
    /// Any other file type.
    Other,
    /// No such path.
    Missing,
    /// A path outside the checkout.
    Outside,
}

/// One `checkout.read` file entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileEntry {
    /// The path as requested.
    pub path: String,
    /// The resolved path.
    pub resolved: String,
    /// What the path resolved to.
    pub kind: EntryKind,
    /// The containing checkout root, for an admitted path.
    pub checkout_root: Option<String>,
    /// The git common directory, for an admitted path.
    pub git_common_dir: Option<String>,
    /// The project root, for an admitted path.
    pub project_root: Option<String>,
    /// The project id, for an admitted path.
    pub project_id: Option<String>,
    /// Base64 of the first bytes of a file, or `None`.
    pub data: Option<String>,
    /// Whether `data` stops short of the file's end.
    pub truncated: bool,
}

/// The result of a `checkout.read` git query.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitResult {
    /// The exit code, or `None` when git did not exit normally.
    pub exit_code: Option<i64>,
    /// Whether the deadline stopped git.
    pub timed_out: bool,
    /// Standard output, base64.
    pub stdout: String,
    /// Standard error, UTF-8 with replacement, at most 64 KiB.
    pub stderr: String,
    /// Whether an output was cut at its budget.
    pub truncated: bool,
}

/// How far a failed command got before it stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeliveryStage {
    /// No effect happened.
    None,
    /// Some effect may have happened.
    Partial,
}

/// A command that failed: a node error reply, or a command the hub could not deliver.
/// It carries the code and stage only; no diagnostic text crosses the seam.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EffectFailure {
    /// The machine-readable code, as Python's `NodeCommandError.code` names it.
    pub code: String,
    /// The stage, when the failure names one.
    pub stage: Option<DeliveryStage>,
}

/// A local inspection before registering an unregistered checkout.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalCheckoutInspection {
    /// The validated project.
    pub project_id: Uuid,
    /// The project name used by the managed clone directory.
    pub project_name: String,
    /// Worktree or clone.
    pub mode: WorkspaceMode,
    /// The requested path.
    pub path: PathBuf,
    /// The registered project checkout on this machine.
    pub source_root: PathBuf,
}

/// Git metadata obtained from local read-only inspection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InspectedCheckout {
    /// The canonical path.
    pub path: PathBuf,
    /// The branch, when attached.
    pub branch_name: Option<String>,
    /// The source repository default branch.
    pub base_branch: String,
    /// The clone origin, if present.
    pub remote_url: Option<String>,
}

/// The checkout effects on the machine that owns a checkout. Each call addresses that
/// machine by id; the implementation refuses a machine with no live node.
pub trait MachineEffects: Send + Sync {
    /// Sends `workspace.merge` to `machine_id`.
    fn workspace_merge(
        &self,
        machine_id: Uuid,
        request: WorkspaceMerge,
    ) -> BoxFut<'_, Result<MergeOutcome, EffectFailure>>;

    /// Sends `workspace.remove` to `machine_id`.
    fn workspace_remove(
        &self,
        machine_id: Uuid,
        request: WorkspaceRemove,
    ) -> BoxFut<'_, Result<RemoveOutcome, EffectFailure>>;

    /// Sends `checkout.status` to `machine_id`.
    fn checkout_status(
        &self,
        machine_id: Uuid,
        request: CheckoutStatusRequest,
    ) -> BoxFut<'_, Result<CheckoutStatus, EffectFailure>>;

    /// Sends `checkout.read` to `machine_id`.
    fn checkout_read(
        &self,
        machine_id: Uuid,
        request: CheckoutRead,
    ) -> BoxFut<'_, Result<CheckoutReadReply, EffectFailure>>;

    /// Inspects a checkout on this machine without registering or removing it.
    fn local_checkout_inspect(
        &self,
        _request: LocalCheckoutInspection,
    ) -> BoxFut<'_, Result<InspectedCheckout, String>> {
        Box::pin(async { Err("checkout_adoption_not_bound".into()) })
    }

    /// Inspect a checkout without running repository-configured helpers during maintenance.
    fn local_checkout_inspect_for_reconciliation(
        &self,
        request: LocalCheckoutInspection,
    ) -> BoxFut<'_, Result<InspectedCheckout, String>> {
        self.local_checkout_inspect(request)
    }

    /// Acquire the same path guard used by local removal. Dropping the lease releases it.
    fn local_checkout_removal_guard(&self, _path: PathBuf) -> BoxFut<'_, Option<Box<dyn Send>>> {
        Box::pin(async { None })
    }

    /// Returns each canonical directory checked by this daemon's sandbox policy.
    fn local_external_write_roots(
        &self,
        _requested: Vec<String>,
    ) -> BoxFut<'_, Result<Vec<String>, String>> {
        Box::pin(async { Err("external_write_validation_not_bound".into()) })
    }

    /// Removes a checkout this machine owns under the shared per-tree removal lock.
    fn local_workspace_remove(
        &self,
        request: LocalWorkspaceRemove,
    ) -> BoxFut<'_, LocalRemoveOutcome>;

    /// Resolves configuration before the caller locks a checkout row for local removal.
    /// The prepared removal must not acquire a database connection.
    fn prepare_local_workspace_removal(&self) -> BoxFut<'_, Option<PreparedLocalRemoval>> {
        Box::pin(async { None })
    }
}

/// The machine effects a worktree create runs after its row is recorded, which this crate
/// does not perform itself. The create handlers find it through
/// `ctx.extension::<Arc<dyn CreateEffects>>()`; with none installed, a create answers
/// unavailable before any effect, the origin fetch included. Either error makes the create
/// roll back: the worktree is removed, and its branch is deleted only when this call
/// created it and its tip is still the fork commit.
pub trait CreateEffects: Send + Sync {
    /// Writes the isolation marker for `checkout` from a validated source snapshot.
    fn isolation_marker(
        &self,
        project: Uuid,
        source_root: &Path,
        checkout: &Path,
        base_commit: &str,
        metadata: IsolationMetadata,
    ) -> BoxFut<'_, Result<(), String>>;

    /// Pins the code index for `checkout`; the MCP create only. An error answers
    /// "Failed to pin code index: {error}" with `code_index_pin_failed`.
    fn pin(&self, checkout: &Path) -> BoxFut<'_, Result<(), String>>;
}

/// A committed marker's original bytes and admitted project identity.
pub struct IsolationMetadata {
    bytes: Vec<u8>,
    project_id: String,
}

impl IsolationMetadata {
    /// The source marker's bytes, with formatting preserved.
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// The admitted ID in the source marker's original spelling.
    pub fn project_id(&self) -> &str {
        &self.project_id
    }
}

/// Refusals before the marker write, or a failure reported by the destination effect.
pub enum IsolationMarkerFailure {
    /// The source guard refused to supply committed metadata.
    Metadata(MetadataRefusal),
    /// The source metadata does not name the admitted project.
    ProjectIdentity,
    /// The destination effect failed.
    Write(String),
}

impl IsolationMarkerFailure {
    /// The public marker failure diagnostic, without source contents.
    pub fn message(self, checkout: &Path) -> String {
        match self {
            Self::Write(message) => message,
            _ => format!(
                "Failed to write isolation marker in isolated environment {}",
                checkout.display()
            ),
        }
    }
}

/// Read committed metadata once and release its guard before returning the snapshot.
pub async fn snapshot_isolation_metadata(
    project: Uuid,
    source_root: &Path,
) -> Result<Option<IsolationMetadata>, IsolationMarkerFailure> {
    let source = source_root.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let Some(bytes) = project_metadata::read_raw_bounded(
            &source,
            project_metadata::MAX_LOCK_WAIT,
            1024 * 1024,
        )
        .map_err(IsolationMarkerFailure::Metadata)?
        else {
            return Ok(None);
        };
        let value: serde_json::Value = serde_json::from_slice(&bytes)
            .map_err(|_| IsolationMarkerFailure::Metadata(MetadataRefusal::Malformed))?;
        let metadata = value
            .as_object()
            .ok_or(IsolationMarkerFailure::Metadata(MetadataRefusal::NotObject))?;
        let project_id = metadata
            .get("id")
            .and_then(serde_json::Value::as_str)
            .filter(|id| id.parse::<Uuid>().ok() == Some(project))
            .ok_or(IsolationMarkerFailure::ProjectIdentity)?;
        Ok(Some(IsolationMetadata {
            bytes,
            project_id: project_id.to_owned(),
        }))
    })
    .await
    .map_err(|_| {
        IsolationMarkerFailure::Metadata(MetadataRefusal::Unreadable(std::io::ErrorKind::Other))
    })?
}

/// Snapshot the source and then write its isolation marker to a worktree.
pub async fn write_isolation_marker(
    effects: &dyn CreateEffects,
    project: Uuid,
    source_root: &Path,
    checkout: &Path,
    base_commit: &str,
) -> Result<(), IsolationMarkerFailure> {
    if let Some(snapshot) = snapshot_isolation_metadata(project, source_root).await? {
        effects
            .isolation_marker(project, source_root, checkout, base_commit, snapshot)
            .await
            .map_err(IsolationMarkerFailure::Write)?;
    }
    Ok(())
}

/// A local removal whose configuration has already been resolved.
pub type PreparedLocalRemoval =
    Box<dyn FnOnce(LocalWorkspaceRemove) -> BoxFut<'static, LocalRemoveOutcome> + Send>;
