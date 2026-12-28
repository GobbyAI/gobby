use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use gobby_agents::effects::{
    CheckoutRead, CheckoutReadReply, CheckoutStatus, CheckoutStatusRequest, EffectFailure,
    LocalRemoveOutcome, LocalWorkspaceRemove, MachineEffects, MergeOutcome, PreparedLocalRemoval,
    RemoveOutcome, WorkspaceMerge, WorkspaceRemove,
};
use gobby_core::route_family::BoxFut;
use tokio::sync::Notify;
use uuid::Uuid;

#[derive(Default)]
pub(super) struct PausedRemoval {
    effects: OnceLock<Arc<dyn MachineEffects>>,
    pub(super) entered: Arc<Notify>,
    pub(super) resume: Arc<Notify>,
}

impl PausedRemoval {
    pub(super) fn bind(&self, effects: Arc<dyn MachineEffects>) {
        assert!(
            self.effects.set(effects).is_ok(),
            "bind fixture effects once"
        );
    }

    fn effects(&self) -> &dyn MachineEffects {
        &**self
            .effects
            .get()
            .expect("bind fixture effects before running")
    }
}

impl MachineEffects for PausedRemoval {
    fn workspace_merge(
        &self,
        machine: Uuid,
        request: WorkspaceMerge,
    ) -> BoxFut<'_, Result<MergeOutcome, EffectFailure>> {
        self.effects().workspace_merge(machine, request)
    }

    fn workspace_remove(
        &self,
        machine: Uuid,
        request: WorkspaceRemove,
    ) -> BoxFut<'_, Result<RemoveOutcome, EffectFailure>> {
        self.effects().workspace_remove(machine, request)
    }

    fn checkout_status(
        &self,
        machine: Uuid,
        request: CheckoutStatusRequest,
    ) -> BoxFut<'_, Result<CheckoutStatus, EffectFailure>> {
        self.effects().checkout_status(machine, request)
    }

    fn checkout_read(
        &self,
        machine: Uuid,
        request: CheckoutRead,
    ) -> BoxFut<'_, Result<CheckoutReadReply, EffectFailure>> {
        self.effects().checkout_read(machine, request)
    }

    fn local_workspace_remove(
        &self,
        request: LocalWorkspaceRemove,
    ) -> BoxFut<'_, LocalRemoveOutcome> {
        self.effects().local_workspace_remove(request)
    }

    fn local_checkout_removal_guard(&self, path: PathBuf) -> BoxFut<'_, Option<Box<dyn Send>>> {
        self.effects().local_checkout_removal_guard(path)
    }

    fn prepare_local_workspace_removal(&self) -> BoxFut<'_, Option<PreparedLocalRemoval>> {
        Box::pin(async move {
            let remove = self.effects().prepare_local_workspace_removal().await?;
            let entered = self.entered.clone();
            let resume = self.resume.clone();
            let paused: PreparedLocalRemoval = Box::new(move |request| {
                Box::pin(async move {
                    entered.notify_one();
                    resume.notified().await;
                    remove(request).await
                })
            });
            Some(paused)
        })
    }
}
