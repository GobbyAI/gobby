use std::path::{Path, PathBuf};
use std::time::Duration;

use gobby_core::route_family::BoxFut;
use uuid::Uuid;

use crate::hook_handlers::worktree::{
    CreateCheckout, CreateProject, Effect, HookScope, PinnedBase, Record, Recovered, Recovery,
    RemoveCheckout, Stage, WitnessUpdate, WorktreeFailure, WorktreePorts, blocking,
    native::{LocalScope, LocalWorktrees, Registry, recovery::Recovering},
    setup::{IndexPin, ProviderHookInstaller, ProviderHookSetup},
};

/// Read and configure the admitted repository and its local registry.
pub trait WorktreeServices: Registry + Sync {
    fn project<'a>(&'a self, cwd: Option<&'a Path>) -> BoxFut<'a, Effect<Option<CreateProject>>>;
    fn base<'a>(&'a self, project: &'a CreateProject) -> BoxFut<'a, Effect<PinnedBase>>;
    fn branch<'a>(&'a self, project: Uuid, name: &'a str) -> BoxFut<'a, Effect<Option<Record>>>;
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

impl<R: WorktreeServices, I> NativeWorktrees<'_, R, I> {
    fn local(&self) -> Effect<LocalWorktrees<'_, R>> {
        let scope = self.scope.ok_or_else(unavailable)?;
        Ok(LocalWorktrees::new(scope, self.registry))
    }

    /// The witness that authorizes this replay, held under the checkout lock.
    fn open_recovery(
        &self,
        request: &CreateCheckout<'_>,
        recovery: &Recovery<'_>,
    ) -> Option<(LocalWorktrees<'_, R>, Recovering)> {
        let local = self.local().ok()?;
        match blocking(|| local.open_recovery(request, recovery)) {
            Ok(held) => held.map(|held| (local, held)),
            Err(error) => {
                tracing::warn!(target: "gobby.hooks", %error, "WORKTREE_CREATE witness grants no recovery");
                None
            }
        }
    }

    /// Before each pending step, still under the lock: no other live session occupies the
    /// checkout, and it is still the witnessed instance.
    async fn may_continue(&self, held: &Recovering, path: &Path, record: Uuid) -> bool {
        let leaving = self.scope.and_then(|scope| scope.owner.session);
        match self.registry.occupied(path, Some(record), leaving).await {
            Ok(false) => {}
            Ok(true) => {
                tracing::warn!(target: "gobby.hooks", "WORKTREE_CREATE recovery stopped for a live occupant");
                return false;
            }
            Err(error) => {
                tracing::warn!(target: "gobby.hooks", %error, "WORKTREE_CREATE recovery occupancy check failed");
                return false;
            }
        }
        match blocking(|| held.prove()) {
            Ok(()) => true,
            Err(error) => {
                tracing::warn!(target: "gobby.hooks", %error, "WORKTREE_CREATE recovery stopped");
                false
            }
        }
    }
}

/// Record a finished step; a lost flag only makes the idempotent step run again.
fn mark(held: &mut Recovering, stage: Stage) {
    if let Err(error) = blocking(|| held.mark(stage)) {
        tracing::warn!(target: "gobby.hooks", %error, "WORKTREE_CREATE witness step was not recorded");
    }
}

impl<R: WorktreeServices, I: ProviderHookInstaller> NativeWorktrees<'_, R, I> {
    /// Run the witnessed checkout's pending setup and pin, then consume the witness once every
    /// step has finished. A setup failure is logged, as on a first run, and keeps the witness.
    async fn complete(
        &self,
        mut held: Recovering,
        request: &CreateCheckout<'_>,
        record: Uuid,
    ) -> Recovered {
        if !held.stages().setup {
            if !self.may_continue(&held, request.path, record).await {
                return Recovered::Refused;
            }
            if blocking(|| held.setup_present(request)) {
                mark(&mut held, Stage::Setup);
            } else {
                let setup = match self.copy_project_metadata(request).await {
                    Ok(()) => self.install_provider_hooks(request.path).await,
                    Err(error) => Err(error),
                };
                match setup {
                    Ok(()) => mark(&mut held, Stage::Setup),
                    Err(error) => {
                        tracing::warn!(target: "gobby.hooks", %error, "WORKTREE_CREATE post-setup failed");
                    }
                }
            }
        }
        if !held.stages().pin {
            if !self.may_continue(&held, request.path, record).await {
                return Recovered::Refused;
            }
            // The pin has no effect this lane can read back; re-pinning the same checkout
            // leaves the index pin as it was.
            if let Err(error) = self.pin_index(request.path).await {
                return Recovered::PinFailed(error);
            }
            mark(&mut held, Stage::Pin);
        }
        if let Err(error) = blocking(|| held.prove()) {
            tracing::warn!(target: "gobby.hooks", %error, "WORKTREE_CREATE recovery stopped");
            return Recovered::Refused;
        }
        let stages = held.stages();
        if stages.row
            && stages.setup
            && stages.pin
            && let Err(error) = blocking(|| held.consume())
        {
            tracing::warn!(target: "gobby.hooks", %error, "WORKTREE_CREATE witness was not consumed");
        }
        Recovered::Completed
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

    async fn find_branch(&self, project: Uuid, name: &str) -> Effect<Option<Record>> {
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
        _: &CreateProject,
        name: &str,
        commit: &str,
    ) -> Effect<()> {
        let local = self.local()?;
        blocking(|| local.clear_missing_branch(name, commit))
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
        let owned = crate::front_door::hook_execution::replay::detached_replay();
        if self.hooks.provider.is_some() && !self.hooks.install_with_owner(path, owned).await {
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

    async fn remove_via_admission(&self, request: &RemoveCheckout<'_>) -> Option<Effect<()>> {
        let scope = self.scope?;
        blocking(|| self.registry.remove_via_admission(scope.owner, request))
    }

    async fn wait_for_checkout(&self, project: &CreateProject, name: &str) -> Effect<()> {
        let scope = self.scope.ok_or_else(unavailable)?;
        let path = self.create_path(project, name);
        loop {
            if !blocking(|| scope.checkout_busy(&path))? {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    async fn create_witnessed_checkout(
        &self,
        request: &CreateCheckout<'_>,
        recovery: Option<&Recovery<'_>>,
    ) -> Effect<()> {
        let scope = self.scope.ok_or_else(unavailable)?;
        let lock = blocking(|| scope.lock_for_create(request))?;
        let owner = scope.owner;
        let repository = scope.repository.to_owned();
        let checkout_root = scope.checkout_root.to_owned();
        let project = request.project.clone();
        let name = request.name.to_owned();
        let path = request.path.to_owned();
        let base = request.base.clone();
        let mode = request.mode;
        let recovery = recovery.map(|recovery| {
            (
                recovery.spool_key.to_owned(),
                recovery.detached_replay,
                recovery.witnesses.to_owned(),
            )
        });

        // The replay can expire while Git runs. The worker owns the checkout lock and
        // filesystem work only. Registry, setup and pinning are downstream of this await.
        tokio::task::spawn_blocking(move || {
            let scope = LocalScope {
                owner,
                repository: &repository,
                checkout_root: &checkout_root,
            };
            let request = CreateCheckout {
                project: &project,
                name: &name,
                path: &path,
                base: &base,
                mode,
            };
            let recovery = recovery
                .as_ref()
                .map(|(spool_key, detached_replay, witnesses)| Recovery {
                    spool_key,
                    detached_replay: *detached_replay,
                    witnesses,
                });
            let result = scope.create_witnessed_checkout(&request, recovery.as_ref(), lock);
            if result.is_err() {
                tracing::warn!(target: "gobby.hooks", "WORKTREE_CREATE checkout worker failed");
            }
            result
        })
        .await
        .map_err(|_| WorktreeFailure("Worktree checkout worker did not complete".into()))?
    }

    async fn record_witness(
        &self,
        request: &CreateCheckout<'_>,
        recovery: &Recovery<'_>,
        update: WitnessUpdate,
    ) {
        let Ok(local) = self.local() else {
            return;
        };
        if let Err(error) = blocking(|| local.record_witness(request, recovery, update)) {
            tracing::warn!(target: "gobby.hooks", %error, "WORKTREE_CREATE witness was not updated");
        }
    }

    async fn adopt_partial(
        &self,
        request: &CreateCheckout<'_>,
        recovery: &Recovery<'_>,
    ) -> Recovered {
        let Some((local, mut held)) = self.open_recovery(request, recovery) else {
            return Recovered::Unwitnessed;
        };
        // A recorded row that is gone was removed on purpose; adoption never restores it.
        if held.stages().row {
            return Recovered::Refused;
        }
        let record = match blocking(|| local.adopt(&held, request)) {
            Ok(record) => record,
            Err(error) => {
                tracing::warn!(target: "gobby.hooks", %error, "WORKTREE_CREATE adoption refused");
                return Recovered::Refused;
            }
        };
        mark(&mut held, Stage::Row);
        self.complete(held, request, record).await
    }

    async fn continue_registered(
        &self,
        request: &CreateCheckout<'_>,
        record: &Record,
        recovery: &Recovery<'_>,
    ) -> Recovered {
        let owner = self.scope.map(|scope| scope.owner);
        if record.path != request.path
            || record.branch != request.name
            || owner.is_none_or(|owner| owner.project != record.project_id)
        {
            return Recovered::Unwitnessed;
        }
        let Some((_, mut held)) = self.open_recovery(request, recovery) else {
            return Recovered::Unwitnessed;
        };
        // Under the checkout lock: the row at the path is still the one this replay found.
        match self.registry.record(request.path).await {
            Ok(current) if current.as_ref() == Some(record) => {}
            Ok(_) => {
                tracing::warn!(target: "gobby.hooks", "WORKTREE_CREATE recovery stopped for a changed row");
                return Recovered::Refused;
            }
            Err(error) => {
                tracing::warn!(target: "gobby.hooks", %error, "WORKTREE_CREATE recovery row check failed");
                return Recovered::Refused;
            }
        }
        if !held.stages().row {
            mark(&mut held, Stage::Row);
        }
        self.complete(held, request, record.id).await
    }
}

fn unavailable() -> WorktreeFailure {
    WorktreeFailure("Admitted local worktree owner unavailable".into())
}
