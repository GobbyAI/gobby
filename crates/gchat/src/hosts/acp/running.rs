use std::collections::{HashMap, HashSet, hash_map::Entry};
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use gobby_core::acp::AcpClient;
use tokio::sync::{Mutex as AsyncMutex, MutexGuard as AsyncMutexGuard, OwnedMutexGuard, watch};
use tokio::time::{Instant, timeout_at};

use super::configured::SessionLaunch;
use crate::hosts::state::{INTERRUPT_LIMIT, STOP_LIMIT};
use crate::hosts::{StopOutcome, UNAVAILABLE};
use crate::ws_turn::TurnIdentity;

pub(super) type ClientSlot = Arc<Slot>;

pub(super) struct Slot {
    client: Arc<AsyncMutex<Option<RunningClient>>>,
    serving_stop: watch::Sender<Option<Instant>>,
}

impl Slot {
    fn new() -> Self {
        Self {
            client: Arc::new(AsyncMutex::new(None)),
            serving_stop: watch::channel(None).0,
        }
    }

    pub(super) async fn lock(&self) -> AsyncMutexGuard<'_, Option<RunningClient>> {
        self.client.lock().await
    }

    pub(super) async fn lock_owned(&self) -> OwnedMutexGuard<Option<RunningClient>> {
        self.client.clone().lock_owned().await
    }

    fn stop_deadline(&self) -> Option<Instant> {
        *self.serving_stop.borrow()
    }

    pub(super) async fn serving_stopped(&self) {
        let mut deadline = self.serving_stop.subscribe();
        let _ = deadline.wait_for(Option::is_some).await;
    }

    pub(super) async fn before_serving_stop<T>(
        &self,
        operation: impl Future<Output = T>,
    ) -> Result<T, &'static str> {
        tokio::select! {
            biased;
            () = self.serving_stopped() => Err(UNAVAILABLE),
            value = operation => Ok(value),
        }
    }
}

pub(super) struct RunningClient {
    pub(super) client: AcpClient,
    pub(super) retiring: bool,
    pub(super) launch: Option<SessionLaunch>,
}

#[derive(Default)]
pub(super) struct RunningClients {
    registry: Mutex<ClientRegistry>,
    #[cfg(test)]
    pub(super) stop_failures: Arc<std::sync::atomic::AtomicUsize>,
}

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
        self.registry.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn get(&self, target: &TurnIdentity) -> Option<ClientSlot> {
        self.registry().slots.get(target).cloned()
    }

    pub(super) fn get_for_turn(
        &self,
        target: &TurnIdentity,
    ) -> Result<Option<ClientSlot>, &'static str> {
        let registry = self.registry();
        if registry.lifecycle.contains(&target.session_id) {
            return Err(UNAVAILABLE);
        }
        let slot = registry.slots.get(target);
        if slot.is_some_and(|slot| slot.stop_deadline().is_some()) {
            return Err(UNAVAILABLE);
        }
        Ok(slot.cloned())
    }

    pub(super) fn allows_turn(&self, target: &TurnIdentity, slot: &ClientSlot) -> bool {
        let registry = self.registry();
        slot.stop_deadline().is_none()
            && !registry.lifecycle.contains(&target.session_id)
            && registry
                .slots
                .get(target)
                .is_some_and(|current| Arc::ptr_eq(current, slot))
    }

    pub(super) async fn pause(
        &self,
        slot: &Slot,
        running: &mut RunningClient,
    ) -> Result<(), String> {
        slot.before_serving_stop(self.pause_checked(running))
            .await?
    }

    async fn pause_checked(&self, running: &mut RunningClient) -> Result<(), String> {
        if !running.retiring {
            if let Some(launch) = &mut running.launch {
                launch.remember_session(&running.client);
            }
            running.retiring = true;
            // Failed cancel delivery is compatible with unconfirmed shutdown.
            let _ = tokio::time::timeout(INTERRUPT_LIMIT, running.client.cancel()).await;
        }
        #[cfg(test)]
        {
            use std::sync::atomic::Ordering::SeqCst;
            if self
                .stop_failures
                .fetch_update(SeqCst, SeqCst, |count| count.checked_sub(1))
                .is_ok()
            {
                return Err("ACP shutdown confirmation unavailable".into());
            }
        }
        running
            .client
            .stop_checked()
            .await
            .map_err(|_| "ACP shutdown confirmation unavailable".to_owned())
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

    pub(super) async fn finish_session(
        &self,
        session_id: &str,
        retire: bool,
    ) -> Result<(), String> {
        let targets: Vec<_> = self
            .registry()
            .slots
            .keys()
            .filter(|target| target.session_id == session_id)
            .cloned()
            .collect();
        for target in targets {
            if let Some(slot) = self.get(&target) {
                self.finish_existing(&target, slot, retire, None).await?;
            }
        }
        Ok(())
    }

    pub(super) async fn discard_paused(&self, target: &TurnIdentity) -> Result<(), String> {
        let Some(slot) = self.get(target) else {
            return Ok(());
        };
        tokio::time::timeout(STOP_LIMIT, async {
            let mut running = slot.lock().await;
            if !self.allows_turn(target, &slot) {
                return Err("ACP turn reservation unavailable".into());
            }
            if let Some(running) = running.as_mut() {
                if !running.retiring {
                    return Err("ACP provider already exists for this target".into());
                }
                self.pause(&slot, running).await?;
            }
            self.retire(target, &slot);
            Ok(())
        })
        .await
        .map_err(|_| "ACP shutdown timed out".to_owned())?
    }

    pub(super) async fn pause_existing(
        &self,
        target: &TurnIdentity,
        slot: ClientSlot,
        connection: &Arc<()>,
    ) -> Result<(), String> {
        self.finish_existing(target, slot, false, Some(connection))
            .await
            .map(|_| ())
    }

    pub(super) async fn start<T, F>(
        self: &Arc<Self>,
        target: TurnIdentity,
        launch: impl FnOnce(ClientSlot) -> F + Send + 'static,
    ) -> Result<T, String>
    where
        T: Send + 'static,
        F: Future<Output = Result<(RunningClient, T), String>> + Send + 'static,
    {
        let slot = Arc::new(Slot::new());
        let mut reservation = slot
            .client
            .clone()
            .try_lock_owned()
            .expect("new client slot");
        self.install(target.clone(), slot.clone())?;
        let clients = self.clone();
        // The reservation survives a dropped start caller. Stop can therefore join
        // the launch under its own deadline before it claims the provider is gone.
        tokio::spawn(async move {
            match launch(slot.clone()).await {
                Ok((running, result)) => {
                    *reservation = Some(running);
                    if slot.stop_deadline().is_some() {
                        Err(UNAVAILABLE.into())
                    } else {
                        Ok(result)
                    }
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

    pub(super) async fn stop_serving(
        &self,
        target: &TurnIdentity,
        deadline: Instant,
    ) -> Result<StopOutcome, String> {
        let Some(slot) = self.get(target) else {
            return Ok(StopOutcome::AlreadyGone);
        };
        let requested = Instant::now();
        if deadline <= requested {
            return Err("ACP shutdown timed out".to_owned());
        }
        slot.serving_stop.send_if_modified(|current| {
            if current.is_some_and(|active| requested < active && active <= deadline) {
                return false;
            }
            *current = Some(deadline);
            true
        });
        let mut running = timeout_at(deadline, slot.lock())
            .await
            .map_err(|_| "ACP shutdown timed out".to_owned())?;
        if !self
            .get(target)
            .is_some_and(|current| Arc::ptr_eq(&current, &slot))
        {
            return Ok(StopOutcome::AlreadyGone);
        }
        if let Some(client) = running.as_mut() {
            Self::confirm_serving_stop(client, deadline).await?;
        }
        Ok(self.retire(target, &slot))
    }

    async fn confirm_serving_stop(
        client: &mut RunningClient,
        deadline: Instant,
    ) -> Result<(), String> {
        // Keep the client and the watchdog receipt in the slot if this call is dropped.
        client.retiring = true;
        timeout_at(deadline, client.client.stop_serving(deadline))
            .await
            .map_err(|_| "ACP shutdown timed out".to_owned())?
            .map_err(|_| "ACP shutdown confirmation unavailable".to_owned())
    }

    pub(super) async fn stop_existing(
        &self,
        target: &TurnIdentity,
        slot: ClientSlot,
    ) -> Result<StopOutcome, String> {
        self.finish_existing(target, slot, true, None).await
    }

    async fn finish_existing(
        &self,
        target: &TurnIdentity,
        slot: ClientSlot,
        retire: bool,
        connection: Option<&Arc<()>>,
    ) -> Result<StopOutcome, String> {
        let requested = Instant::now();
        let cutoff = requested + STOP_LIMIT;
        timeout_at(cutoff, async {
            let mut running = slot.lock().await;
            if !self
                .get(target)
                .is_some_and(|current| Arc::ptr_eq(&current, &slot))
            {
                return Ok(StopOutcome::AlreadyGone);
            }
            if let Some(running) = running.as_mut() {
                if let Some(connection) = connection
                    && !running
                        .launch
                        .as_ref()
                        .is_some_and(|launch| Arc::ptr_eq(&launch.connection, connection))
                {
                    return Ok(StopOutcome::AlreadyGone);
                }
                if let Err(error) = self.pause(&slot, running).await {
                    let Some(deadline) = slot.stop_deadline() else {
                        return Err(error);
                    };
                    let deadline = if deadline <= requested {
                        cutoff
                    } else {
                        deadline.min(cutoff)
                    };
                    Self::confirm_serving_stop(running, deadline).await?;
                }
            }
            Ok(if retire {
                self.retire(target, &slot)
            } else {
                StopOutcome::Stopped
            })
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
