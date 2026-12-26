use std::collections::{HashMap, HashSet, hash_map::Entry};
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use gobby_core::acp::AcpClient;
use tokio::sync::Mutex as AsyncMutex;

use super::configured::SessionLaunch;
use crate::hosts::StopOutcome;
use crate::hosts::state::{INTERRUPT_LIMIT, STOP_LIMIT};
use crate::ws_turn::TurnIdentity;

type ClientSlot = Arc<AsyncMutex<Option<RunningClient>>>;

pub(super) struct RunningClient {
    pub(super) client: AcpClient,
    pub(super) retiring: bool,
    pub(super) launch: Option<SessionLaunch>,
}

impl RunningClient {
    pub(super) async fn stop(&mut self) -> Result<(), String> {
        if !self.retiring {
            self.retiring = true;
            // A cancel delivery error does not provide shutdown proof. Continue
            // to checked stop even when the writer is already closed.
            let _ = tokio::time::timeout(INTERRUPT_LIMIT, self.client.cancel()).await;
        }
        self.client
            .stop_checked()
            .await
            .map_err(|_| "ACP shutdown confirmation unavailable".to_owned())
    }
}

#[derive(Default)]
pub(super) struct RunningClients(Mutex<ClientRegistry>);

#[derive(Default)]
struct ClientRegistry {
    slots: HashMap<TurnIdentity, ClientSlot>,
    lifecycle: HashSet<String>,
}

pub(super) struct LifecycleLease<'a> {
    clients: &'a RunningClients,
    session_id: String,
}

impl Drop for LifecycleLease<'_> {
    fn drop(&mut self) {
        self.clients.registry().lifecycle.remove(&self.session_id);
    }
}

impl RunningClients {
    fn registry(&self) -> MutexGuard<'_, ClientRegistry> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn get(&self, target: &TurnIdentity) -> Option<ClientSlot> {
        self.registry().slots.get(target).cloned()
    }

    pub(super) fn reserve_lifecycle(&self, session_id: &str) -> Result<LifecycleLease<'_>, String> {
        if !self.registry().lifecycle.insert(session_id.to_owned()) {
            return Err("ACP lifecycle operation already running".into());
        }
        Ok(LifecycleLease {
            clients: self,
            session_id: session_id.to_owned(),
        })
    }

    pub(super) async fn stop_session(&self, session_id: &str) -> Result<(), String> {
        let targets: Vec<_> = self
            .registry()
            .slots
            .keys()
            .filter(|target| target.session_id == session_id)
            .cloned()
            .collect();
        for target in targets {
            self.stop(&target).await?;
        }
        Ok(())
    }

    pub(super) async fn start<T: Send + 'static>(
        self: &Arc<Self>,
        target: TurnIdentity,
        launch: impl Future<Output = Result<(RunningClient, T), String>> + Send + 'static,
    ) -> Result<T, String> {
        let slot = Arc::new(AsyncMutex::new(None));
        let mut reservation = slot.clone().try_lock_owned().expect("new client slot");
        self.install(target.clone(), slot.clone())?;
        let clients = self.clone();
        // The reservation survives a dropped start caller. Stop can therefore join
        // the launch under its own deadline before it claims the provider is gone.
        tokio::spawn(async move {
            match launch.await {
                Ok((running, result)) => {
                    *reservation = Some(running);
                    Ok(result)
                }
                Err(error) => {
                    clients.retire(&target, &slot);
                    Err(error)
                }
            }
        })
        .await
        .map_err(|_| "ACP startup worker failed".to_owned())?
    }

    pub(super) async fn stop(&self, target: &TurnIdentity) -> Result<StopOutcome, String> {
        let Some(slot) = self.get(target) else {
            return Ok(StopOutcome::AlreadyGone);
        };
        self.stop_existing(target, slot).await
    }

    pub(super) async fn stop_existing(
        &self,
        target: &TurnIdentity,
        slot: ClientSlot,
    ) -> Result<StopOutcome, String> {
        tokio::time::timeout(STOP_LIMIT, async {
            let mut running = slot.lock().await;
            if !self
                .get(target)
                .is_some_and(|current| Arc::ptr_eq(&current, &slot))
            {
                return Ok(StopOutcome::AlreadyGone);
            }
            if let Some(running) = running.as_mut() {
                running.stop().await?;
            }
            Ok(self.retire(target, &slot))
        })
        .await
        .map_err(|_| "ACP shutdown timed out".to_owned())?
    }

    fn install(&self, target: TurnIdentity, slot: ClientSlot) -> Result<(), &'static str> {
        let mut registry = self.registry();
        if registry.lifecycle.contains(&target.session_id) {
            return Err("ACP lifecycle operation owns this session");
        }
        match registry.slots.entry(target) {
            Entry::Vacant(entry) => {
                entry.insert(slot);
                Ok(())
            }
            Entry::Occupied(_) => Err("ACP provider already exists for this target"),
        }
    }

    pub(super) fn retire(&self, target: &TurnIdentity, slot: &ClientSlot) -> StopOutcome {
        let mut registry = self.registry();
        let slots = &mut registry.slots;
        if slots
            .get(target)
            .is_some_and(|current| Arc::ptr_eq(current, slot))
        {
            slots.remove(target);
            StopOutcome::Stopped
        } else {
            StopOutcome::AlreadyGone
        }
    }
}
