use std::sync::Arc;

use gobby_agents::messaging::wake::LiveWake;
use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::{FenceCapture, Pool};
use gobby_core::recovery_step::{RecoveryRefused, RecoveryRegistry};
use gobby_core::route_family::BoxFut;
use gobby_sessions::StatusWorker;
use gobby_sessions::events::StatusEffects;
use uuid::Uuid;

pub(super) type Dispatch =
    dyn Fn(Uuid) -> BoxFut<'static, Result<LiveWake, DomainError>> + Send + Sync;

pub(super) struct WakeReplay;

impl WakeReplay {
    pub(super) fn new(_pool: Arc<Pool>, _machine: Uuid, _dispatch: Arc<Dispatch>) -> Self {
        Self
    }

    fn register(self: &Arc<Self>, _registry: &RecoveryRegistry) -> Result<(), RecoveryRefused> {
        Ok(())
    }

    fn subscribe(self: &Arc<Self>, downstream: Arc<StatusWorker>) -> Arc<StatusWorker> {
        downstream
    }

    pub(super) async fn open(&self, _fence: FenceCapture) -> Result<(), DomainError> {
        Ok(())
    }

    async fn transition(&self, _effects: StatusEffects) -> Result<Option<LiveWake>, DomainError> {
        Ok(None)
    }

    async fn close(&self) -> Result<(), DomainError> {
        Ok(())
    }
}

#[cfg(test)]
#[path = "replay/tests.rs"]
pub(super) mod tests;
