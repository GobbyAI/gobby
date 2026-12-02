//! Lifetime of an admitted socket, shared by both transport forms.

use std::future::Future;
use std::sync::Arc;

use gobby_core::admission::Caller;
use gobby_core::family::websocket::{
    WsConnection, WsConnectionId, WsDisconnectReason, WsFrame, WsLifecyclePort,
};
use gobby_core::route_family::BoxFut;
use tokio::sync::watch;

use super::broker::{BroadcastBroker, Registration};
use super::scheduler::{DurableWork, Scheduler};
use super::transport::SHUTDOWN;

#[derive(Clone, Copy, Default, Eq, PartialEq)]
enum Phase {
    #[default]
    Running,
    Deactivating,
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "reached once NativeWs shutdown runs it")
    )]
    Closing,
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "reached once NativeWs shutdown runs it")
    )]
    Finished,
}

#[derive(Clone, Copy, Default)]
struct State {
    phase: Phase,
    connections: usize,
}

#[derive(Default)]
pub(super) struct ConnectionRuntime {
    state: watch::Sender<State>,
    durable: Arc<DurableWork>,
}

impl ConnectionRuntime {
    fn enroll(&self) -> bool {
        self.state.send_if_modified(|state| {
            if state.phase != Phase::Running {
                return false;
            }
            state.connections += 1;
            true
        })
    }

    pub(super) fn scheduler(&self) -> Scheduler {
        Scheduler::new(self.durable.clone())
    }

    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "NativeWs shutdown is not wired yet")
    )]
    pub(super) async fn shutdown(&self, deactivate: impl Future<Output = ()>) {
        let mut state = self.state.subscribe();
        let started = self.state.send_if_modified(|state| {
            if state.phase != Phase::Running {
                return false;
            }
            state.phase = Phase::Deactivating;
            true
        });
        if !started {
            let _ = state.wait_for(|state| state.phase == Phase::Finished).await;
            return;
        }
        deactivate.await;
        self.state.send_modify(|state| state.phase = Phase::Closing);
        let _ = state.wait_for(|state| state.connections == 0).await;
        self.durable.drain().await;
        self.state
            .send_modify(|state| state.phase = Phase::Finished);
    }
}

pub(super) struct Connection {
    runtime: Arc<ConnectionRuntime>,
    broker: BroadcastBroker,
    registration: Registration,
    context: Arc<WsConnection>,
    lifecycle: Vec<Arc<dyn WsLifecyclePort>>,
}

impl Connection {
    pub(super) fn new(
        runtime: Arc<ConnectionRuntime>,
        broker: BroadcastBroker,
        registration: Registration,
        caller: Caller,
        lifecycle: Vec<Arc<dyn WsLifecyclePort>>,
    ) -> Option<Self> {
        if !runtime.enroll() {
            broker.disconnect(&registration);
            return None;
        }
        let context = Arc::new(WsConnection {
            id: WsConnectionId::new(registration.id().get()),
            caller,
            sender: broker.sender(&registration),
        });
        Some(Self {
            runtime,
            broker,
            registration,
            context,
            lifecycle,
        })
    }

    pub(super) fn context(&self) -> &Arc<WsConnection> {
        &self.context
    }

    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "the bridged transport reads its welcome in run_with"
        )
    )]
    pub(super) async fn run(
        self,
        welcome: WsFrame,
        writer_done: impl Future,
        drive: impl for<'a> FnOnce(&'a mut Scheduler) -> BoxFut<'a, ()>,
    ) {
        self.run_with(writer_done, move |scheduler, greeting| {
            // The drive's future is polled only once the welcome was written.
            let drive = drive(scheduler);
            Box::pin(async move {
                if greeting.send(welcome).await {
                    drive.await;
                }
            })
        })
        .await;
    }

    /// Runs an enrolled connection whose drive obtains the welcome itself. The connect
    /// hooks run only once [`Welcome::send`] reaches the socket; a drive that returns
    /// without sending it ends the connection with its disconnect hooks alone.
    pub(super) async fn run_with(
        mut self,
        writer_done: impl Future,
        drive: impl for<'a> FnOnce(&'a mut Scheduler, Welcome<'a>) -> BoxFut<'a, ()>,
    ) {
        let mut state = self.runtime.state.subscribe();
        let mut scheduler = self.runtime.scheduler();
        let shutdown_close = tokio::select! {
            biased;
            _ = state.wait_for(|state| matches!(state.phase, Phase::Closing | Phase::Finished)) => true,
            _ = writer_done => false,
            _ = drive(&mut scheduler, Welcome { connection: &self }) => false,
        };
        if shutdown_close {
            let close = self.context.sender.close(1001, SHUTDOWN.into());
            scheduler.cancel().await;
            let _ = close.await;
        } else {
            self.broker.disconnect(&self.registration);
            scheduler.cancel().await;
        }
        // A peer can retire during deactivation, before it is safe to run hooks.
        let shutdown = state
            .wait_for(|state| state.phase != Phase::Deactivating)
            .await
            .is_ok_and(|state| state.phase != Phase::Running);
        let reason = if shutdown {
            WsDisconnectReason::DaemonShutdown
        } else {
            WsDisconnectReason::SocketClose
        };
        self.disconnected(reason).await;
    }

    async fn connected(&self) {
        for hook in &self.lifecycle {
            if let Err(error) = hook.connected(&self.context).await {
                tracing::warn!(
                    ?error,
                    connection = self.context.id.get(),
                    "WebSocket connect hook failed"
                );
            }
        }
    }

    async fn disconnected(&mut self, reason: WsDisconnectReason) {
        self.lifecycle.sort_by_key(|hook| hook.disconnect_phase());
        for hook in &self.lifecycle {
            if let Err(error) = hook.disconnected(&self.context, reason).await {
                tracing::warn!(
                    ?error,
                    connection = self.context.id.get(),
                    ?reason,
                    "WebSocket disconnect hook failed"
                );
            }
        }
    }
}

/// The one welcome a running connection writes before its connect hooks.
pub(super) struct Welcome<'a> {
    connection: &'a Connection,
}

impl Welcome<'_> {
    /// Writes the welcome through the connection's acknowledged sender, then runs the
    /// connect hooks. Returns false, with no hook run, when the write failed.
    pub(super) async fn send(self, frame: WsFrame) -> bool {
        if self.connection.context.sender.send(frame).await.is_err() {
            return false;
        }
        self.connection.connected().await;
        true
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.broker.disconnect(&self.registration);
        self.runtime
            .state
            .send_modify(|state| state.connections -= 1);
    }
}
