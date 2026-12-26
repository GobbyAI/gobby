use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use gobby_core::acp::AcpClient;
use tokio::sync::Mutex as AsyncMutex;

use crate::hosts::StopOutcome;
use crate::ws_turn::TurnIdentity;

type ClientSlot = Arc<AsyncMutex<AcpClient>>;

#[derive(Default)]
pub(super) struct RunningClients(Mutex<HashMap<TurnIdentity, ClientSlot>>);

impl RunningClients {
    pub(super) fn get(&self, target: &TurnIdentity) -> Option<ClientSlot> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(target)
            .cloned()
    }

    pub(super) async fn stop(&self, target: &TurnIdentity) -> Result<StopOutcome, String> {
        let Some(slot) = self.get(target) else {
            return Ok(StopOutcome::AlreadyGone);
        };
        let mut client = slot.lock().await;
        client.stop().await;
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(target);
        Ok(StopOutcome::Stopped)
    }

    pub(super) fn insert_fixture(&self, target: TurnIdentity, client: AcpClient) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(target, Arc::new(AsyncMutex::new(client)));
    }
}
