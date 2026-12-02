//! Lifetime of an admitted socket, shared by both transport forms.

use std::future::Future;
use std::sync::Arc;

use gobby_core::admission::Caller;
use gobby_core::family::websocket::{WsConnection, WsConnectionId, WsFrame, WsLifecyclePort};
use gobby_core::route_family::BoxFut;
use tokio::sync::oneshot;

use super::broker::{BroadcastBroker, Registration};
use super::scheduler::Scheduler;

#[derive(Default)]
pub(super) struct ConnectionRuntime;

impl ConnectionRuntime {
    pub(super) fn scheduler(&self) -> Scheduler {
        Scheduler
    }

    pub(super) async fn shutdown(&self, deactivate: impl Future<Output = ()>) {
        deactivate.await;
    }
}

pub(super) struct Connection(Arc<WsConnection>);

impl Connection {
    pub(super) fn new(
        _runtime: Arc<ConnectionRuntime>,
        broker: BroadcastBroker,
        registration: Registration,
        caller: Caller,
        _lifecycle: Vec<Arc<dyn WsLifecyclePort>>,
    ) -> Option<Self> {
        Some(Self(Arc::new(WsConnection {
            id: WsConnectionId::new(registration.id().get()),
            caller,
            sender: broker.sender(&registration),
        })))
    }

    pub(super) fn context(&self) -> &Arc<WsConnection> {
        &self.0
    }

    pub(super) async fn run(
        self,
        _welcome: WsFrame,
        _writer_done: oneshot::Receiver<()>,
        _drive: impl for<'a> FnOnce(&'a mut Scheduler) -> BoxFut<'a, ()>,
    ) {
    }
}
