//! Local transport entries share the gateway's incarnation and effect fences.

use std::future::pending;
use std::sync::Arc;

use uuid::Uuid;

use super::{
    AtomicU64, BackendStatus, BoxFut, EffectBarrier, Entry, EntryState, Instant, OwnerKey,
    SWEEP_INTERVAL, SessionTable, Ticket, lock, watch,
};

pub(super) enum Origin {
    Proxy(watch::Receiver<BackendStatus>),
    Native(watch::Sender<()>),
}

impl Origin {
    pub(super) fn proxy_snapshot(&self) -> Option<&watch::Receiver<BackendStatus>> {
        match self {
            Self::Proxy(snapshot) => Some(snapshot),
            Self::Native(_) => None,
        }
    }
}

pub(in crate::mcp) struct NativeSession {
    pub(in crate::mcp) ticket: Ticket,
    pub(in crate::mcp) closed: watch::Receiver<()>,
}

impl OwnerKey {
    fn user(&self) -> &str {
        match self {
            Self::ApiKey { user_id, .. } | Self::Browser { user_id, .. } => user_id,
        }
    }
}

impl SessionTable {
    pub(in crate::mcp) fn native_only(barrier: Option<Arc<dyn EffectBarrier>>) -> Self {
        Self {
            backend: None,
            internal: None,
            barrier,
            shared: Default::default(),
            probes: AtomicU64::new(0),
        }
    }

    pub(in crate::mcp) fn open_native(&self, owner: OwnerKey) -> Option<String> {
        let mut inner = lock(&self.shared);
        if inner.native_stopped || owner.user().is_empty() {
            return None;
        }
        let id = loop {
            let id = Uuid::new_v4().simple().to_string();
            if !inner.entries.contains_key(&id) {
                break id;
            }
        };
        inner.incarnations += 1;
        let incarnation = inner.incarnations;
        inner.entries.insert(
            id.clone(),
            Entry {
                incarnation,
                owner,
                origin: Origin::Native(watch::Sender::default()),
                state: EntryState::Open,
                state_version: 0,
                last_request: Instant::now(),
                in_flight: 0,
                open_streams: 0,
            },
        );
        Some(id)
    }

    pub(in crate::mcp) fn native_session(
        &self,
        id: &str,
        owner: &OwnerKey,
    ) -> Option<NativeSession> {
        let now = Instant::now();
        let mut inner = lock(&self.shared);
        let entry = inner.entries.get_mut(id)?;
        let closed = entry.native_owner(owner, now)?.subscribe();
        entry.last_request = now;
        Some(NativeSession {
            ticket: Ticket {
                session_id: id.to_owned(),
                incarnation: entry.incarnation,
                state_version: entry.state_version,
                backend: None,
            },
            closed,
        })
    }

    pub(in crate::mcp) fn delete_native(&self, id: &str, owner: &OwnerKey) -> Option<()> {
        let mut inner = lock(&self.shared);
        inner.entries.get(id)?.native_owner(owner, Instant::now())?;
        inner.entries.remove(id);
        Some(())
    }

    pub(in crate::mcp) fn stop_native(&self) {
        let mut inner = lock(&self.shared);
        inner.native_stopped = true;
        inner
            .entries
            .retain(|_, entry| entry.origin.proxy_snapshot().is_some());
    }

    /// Sweep idle entries and respond promptly to changes to the worker generation.
    pub fn cleanup(self: Arc<Self>) -> BoxFut<'static, ()> {
        let mut backend = self.backend.clone();
        Box::pin(async move {
            let mut ticks = tokio::time::interval(SWEEP_INTERVAL);
            ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                self.sweep();
                tokio::select! {
                    closed = backend_closed(&mut backend) => {
                        if closed {
                            backend = None;
                        }
                    }
                    _ = ticks.tick() => {}
                }
            }
        })
    }
}

impl Entry {
    fn native_owner(&self, owner: &OwnerKey, now: Instant) -> Option<&watch::Sender<()>> {
        let Origin::Native(closed) = &self.origin else {
            return None;
        };
        (self.owner.user() == owner.user() && self.state == EntryState::Open && self.alive(now))
            .then_some(closed)
    }
}

async fn backend_closed(backend: &mut Option<watch::Receiver<BackendStatus>>) -> bool {
    match backend {
        Some(backend) => backend.changed().await.is_err(),
        None => pending().await,
    }
}
