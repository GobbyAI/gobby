use std::path::{Path, PathBuf};

use gobby_core::route_family::BoxFut;
use tokio::runtime::{Handle, RuntimeFlavor};
use uuid::Uuid;

use crate::hook_handlers::worktree::{
    CreateCheckout, CreateProject, Effect, HookScope, PinnedBase, Record, RemoveCheckout,
    WorktreeFailure, WorktreePorts,
    native::{LocalScope, LocalWorktrees, Registry},
    setup::{IndexPin, ProviderHookInstaller, ProviderHookSetup},
};

/// Read and configure the admitted repository and its local registry.
pub trait WorktreeServices: Registry + Sync {
    fn project<'a>(&'a self, cwd: Option<&'a Path>) -> BoxFut<'a, Effect<Option<CreateProject>>>;
    fn base<'a>(&'a self, project: &'a CreateProject) -> BoxFut<'a, Effect<PinnedBase>>;
    fn branch<'a>(&'a self, project: Uuid, name: &'a str) -> BoxFut<'a, Option<Record>>;
    fn checkout_head<'a>(
        &'a self,
        project: &'a CreateProject,
        record: &'a Record,
    ) -> BoxFut<'a, Effect<Option<String>>>;
    fn branch_tip<'a>(
        &'a self,
        project: &'a CreateProject,
        name: &'a str,
    ) -> BoxFut<'a, Effect<Option<String>>>;
    fn delete(&self, id: Uuid) -> BoxFut<'_, Effect<()>>;
    fn copy_metadata<'a>(&'a self, request: &'a CreateCheckout<'a>) -> BoxFut<'a, Effect<()>>;
    fn repo<'a>(&'a self, path: &'a Path) -> BoxFut<'a, Option<PathBuf>>;
    fn foreign<'a>(&'a self, path: &'a Path) -> BoxFut<'a, Effect<bool>>;
    fn record<'a>(&'a self, path: &'a Path) -> BoxFut<'a, Effect<Option<Record>>>;
    fn registration_gone<'a>(
        &'a self,
        repo: &'a Path,
        record: &'a Record,
    ) -> BoxFut<'a, Effect<bool>>;
    fn occupied<'a>(
        &'a self,
        path: &'a Path,
        record: Option<Uuid>,
        leaving: Option<Uuid>,
    ) -> BoxFut<'a, Effect<bool>>;
}

/// Pins a new checkout into its parent's code index, reading whether indexing runs per call.
pub trait CheckoutPin: Sync {
    fn pin<'a>(&'a self, path: &'a Path) -> BoxFut<'a, Effect<()>>;
}

impl CheckoutPin for IndexPin {
    fn pin<'a>(&'a self, path: &'a Path) -> BoxFut<'a, Effect<()>> {
        Box::pin(IndexPin::pin(self, path))
    }
}

pub struct NativeWorktrees<'a, R, I> {
    pub scope: Option<LocalScope<'a>>,
    pub registry_enabled: bool,
    pub registry: &'a R,
    pub hooks: &'a ProviderHookSetup<I>,
    pub index: &'a dyn CheckoutPin,
}

/// Run blocking Git and filesystem work in this task, handing the worker's other tasks to
/// another worker. A single-threaded runtime has none to hand them to.
fn blocking<T>(work: impl FnOnce() -> T) -> T {
    match Handle::current().runtime_flavor() {
        RuntimeFlavor::CurrentThread => work(),
        _ => tokio::task::block_in_place(work),
    }
}

impl<R: WorktreeServices, I> NativeWorktrees<'_, R, I> {
    fn local(&self) -> Effect<LocalWorktrees<'_, R>> {
        let scope = self.scope.ok_or_else(unavailable)?;
        Ok(LocalWorktrees::new(scope, self.registry))
    }
}

impl<R: WorktreeServices, I: ProviderHookInstaller> WorktreePorts for NativeWorktrees<'_, R, I> {
    fn scope(&self) -> HookScope {
        self.scope
            .map_or(HookScope::Node, |scope| HookScope::Local {
                session_id: scope.owner.session,
            })
    }

    fn registry_enabled(&self) -> bool {
        self.registry_enabled
    }

    async fn resolve_create_project(&self, cwd: Option<&Path>) -> Effect<Option<CreateProject>> {
        let scope = self.scope.ok_or_else(unavailable)?;
        Ok(self
            .registry
            .project(cwd)
            .await?
            .filter(|project| project.project_id == Some(scope.owner.project)))
    }

    async fn select_base(&self, project: &CreateProject) -> Effect<PinnedBase> {
        self.registry.base(project).await
    }

    async fn find_branch(&self, project: Uuid, name: &str) -> Option<Record> {
        self.registry.branch(project, name).await
    }

    async fn checkout_exists(&self, record: &Record) -> bool {
        tokio::fs::try_exists(&record.path).await.unwrap_or(true)
    }

    async fn read_checkout_head(
        &self,
        project: &CreateProject,
        record: &Record,
    ) -> Effect<Option<String>> {
        self.registry.checkout_head(project, record).await
    }

    async fn cleanup_cargo(&self, record: &Record) -> Effect<()> {
        let owner = self.scope.ok_or_else(unavailable)?.owner;
        blocking(|| self.registry.clean_cargo(owner, record))
    }

    async fn read_branch_tip(&self, project: &CreateProject, name: &str) -> Effect<Option<String>> {
        self.registry.branch_tip(project, name).await
    }

    async fn remove_missing_registration(
        &self,
        project: &CreateProject,
        name: &str,
        commit: &str,
    ) -> Effect<()> {
        let id = project.project_id.ok_or_else(unavailable)?;
        let record = self.registry.branch(id, name).await;
        let local = self.local()?;
        blocking(|| {
            if let Some(record) = &record {
                local.clear_missing_registration(record, commit)?;
            }
            local.clear_missing_branch(name, commit)
        })
    }

    /// Python's `generate_worktree_path`: the managed root, the repository's folder name, then
    /// the branch as a folder name.
    fn create_path(&self, project: &CreateProject, name: &str) -> PathBuf {
        let mut path = self
            .scope
            .map_or_else(PathBuf::new, |scope| scope.checkout_root.to_owned());
        if let Some(repository) = project.repo.file_name() {
            path.push(repository);
        }
        path.push(gobby_agents::checkout_dir_name(name));
        path
    }

    async fn create_checkout(&self, request: &CreateCheckout<'_>) -> Effect<()> {
        let local = self.local()?;
        blocking(|| local.create_checkout(request))
    }

    async fn delete_record(&self, id: Uuid) -> Effect<()> {
        self.registry.delete(id).await
    }

    async fn create_record(&self, request: &CreateCheckout<'_>, project: Uuid) -> Effect<Uuid> {
        self.replace_record(request, None, project).await
    }

    async fn replace_record(
        &self,
        request: &CreateCheckout<'_>,
        existing: Option<&Record>,
        project: Uuid,
    ) -> Effect<Uuid> {
        if self
            .scope
            .is_none_or(|scope| scope.owner.project != project)
        {
            return Err(unavailable());
        }
        let local = self.local()?;
        blocking(|| local.replace_record(existing, request))
    }

    async fn copy_project_metadata(&self, request: &CreateCheckout<'_>) -> Effect<()> {
        self.registry.copy_metadata(request).await
    }

    async fn install_provider_hooks(&self, path: &Path) -> Effect<()> {
        if self.hooks.provider.is_some() && !self.hooks.install(path).await {
            return Err(WorktreeFailure("Provider hook setup failed".into()));
        }
        Ok(())
    }

    async fn pin_index(&self, path: &Path) -> Effect<()> {
        self.index.pin(path).await
    }

    async fn rollback_checkout(&self, request: &CreateCheckout<'_>) -> Effect<()> {
        let local = self.local()?;
        blocking(|| local.rollback_checkout(request))
    }

    async fn find_repo(&self, path: &Path) -> Option<PathBuf> {
        self.registry.repo(path).await
    }

    async fn owned_elsewhere(&self, path: &Path) -> Effect<bool> {
        self.registry.foreign(path).await
    }

    async fn find_path(&self, path: &Path) -> Effect<Option<Record>> {
        self.registry.record(path).await
    }

    async fn probe_deleted(&self, repo: &Path, record: &Record) -> Effect<bool> {
        self.registry.registration_gone(repo, record).await
    }

    async fn occupied(
        &self,
        path: &Path,
        record: Option<Uuid>,
        leaving: Option<Uuid>,
    ) -> Effect<bool> {
        self.registry.occupied(path, record, leaving).await
    }

    async fn remove_checkout(&self, request: &RemoveCheckout<'_>) -> Effect<()> {
        let local = self.local()?;
        blocking(|| local.remove_checkout(request))
    }
}

fn unavailable() -> WorktreeFailure {
    WorktreeFailure("Admitted local worktree owner unavailable".into())
}
