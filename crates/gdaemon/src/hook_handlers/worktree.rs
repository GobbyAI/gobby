use std::fmt;
use std::future::Future;
use std::path::{Path, PathBuf};

use gobby_ingress::seams::HandlerError;
use gobby_workflows::event::{HookEvent, HookEventType, HookResponse};
use uuid::Uuid;

use super::unavailable;

/// Scope from verified ingress facts.
#[derive(Clone, Copy)]
pub enum HookScope {
    Local { session_id: Option<Uuid> },
    Node,
}

#[derive(Debug, PartialEq, Eq)]
pub struct CreateProject {
    pub repo: PathBuf,
    pub project_id: Option<Uuid>,
}

#[derive(Debug, PartialEq, Eq)]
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

#[derive(Debug, PartialEq, Eq)]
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

type Effect<T> = Result<T, WorktreeFailure>;

pub trait WorktreePorts {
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
    ) -> impl Future<Output = Option<Record>> + Send;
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
}

pub async fn worktree_create(
    _event: &mut HookEvent,
    _ports: &impl WorktreePorts,
) -> Result<HookResponse, HandlerError> {
    Err(unavailable(HookEventType::WorktreeCreate))
}

pub async fn worktree_remove(
    _event: &mut HookEvent,
    _ports: &impl WorktreePorts,
) -> Result<HookResponse, HandlerError> {
    Err(unavailable(HookEventType::WorktreeRemove))
}

#[cfg(test)]
#[path = "worktree/tests.rs"]
mod tests;

#[path = "worktree/native.rs"]
pub mod native;
