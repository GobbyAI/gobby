//! Lifetime of an admitted socket, shared by both transport forms.

use std::future::Future;
use std::sync::Arc;

use gobby_core::admission::Caller;
use gobby_core::family::websocket::{
    WsConnection, WsConnectionId, WsDisconnectReason, WsFrame, WsLifecyclePort, WsSendRefused,
    WsSender,
};
use gobby_core::route_family::BoxFut;
use tokio::sync::watch;

use super::broker::{BroadcastBroker, Registration};
use super::lifetime::{End, Lifetime};
use super::scheduler::{DurableWork, Scheduler};
use super::transport::SHUTDOWN;

#[derive(Clone, Copy, Default, Eq, PartialEq)]
enum Phase {
    #[default]
    Running,
    Deactivating,
    Closing,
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
    /// Held by the one [`Self::shutdown`] call that advances the phases.
    stopping: tokio::sync::Mutex<()>,
}

/// One socket's place in the count [`ConnectionRuntime::shutdown`] waits on. It carries no
/// caller and runs no hook.
pub(super) struct Enrollment(Arc<ConnectionRuntime>);

impl Drop for Enrollment {
    fn drop(&mut self) {
        self.0.state.send_modify(|state| state.connections -= 1);
    }
}

impl ConnectionRuntime {
    /// Counts a socket until the returned enrollment drops; None once shutdown has begun.
    pub(super) fn enroll(self: &Arc<Self>) -> Option<Enrollment> {
        let enrolled = self.state.send_if_modified(|state| {
            if state.phase != Phase::Running {
                return false;
            }
            state.connections += 1;
            true
        });
        enrolled.then(|| Enrollment(Arc::clone(self)))
    }

    pub(super) fn scheduler(&self) -> Scheduler {
        Scheduler::new(self.durable.clone())
    }

    /// Refuses new connections. One that ends from here on runs its disconnect hooks only once
    /// [`Self::shutdown`] has deactivated, with the shutdown reason.
    pub(super) fn begin_shutdown(&self) {
        self.state.send_if_modified(|state| {
            let running = state.phase == Phase::Running;
            if running {
                state.phase = Phase::Deactivating;
            }
            running
        });
    }

    /// Runs `deactivate`, ends every connection and drains the durable work. A call dropped
    /// part way leaves the phase it reached, and the next call goes on from there. Dropping it
    /// during the drain aborts the work left, as the drain's own bound does.
    pub(super) async fn shutdown(&self, deactivate: impl Future<Output = ()>) {
        self.begin_shutdown();
        let _turn = self.stopping.lock().await;
        let mut state = self.state.subscribe();
        let phase = state.borrow().phase;
        if phase == Phase::Finished {
            return;
        }
        if phase == Phase::Deactivating {
            deactivate.await;
            self.state.send_modify(|state| state.phase = Phase::Closing);
        }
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
    lifetime: Option<Lifetime>,
    /// Dropped after [`Drop::drop`] has disconnected the registration.
    _enrollment: Enrollment,
}

struct TransportSender {
    sink: Arc<dyn WsSender>,
    inbound_message_limit: usize,
}

impl WsSender for TransportSender {
    fn inbound_message_limit(&self) -> Option<usize> {
        Some(self.inbound_message_limit)
    }

    fn subscribe_workspace(
        &self,
        workspace_id: &str,
        project_id: Option<&str>,
    ) -> Result<(), WsSendRefused> {
        self.sink.subscribe_workspace(workspace_id, project_id)
    }

    fn send(&self, frame: WsFrame) -> BoxFut<'_, Result<(), WsSendRefused>> {
        self.sink.send(frame)
    }

    fn close(&self, code: u16, reason: String) -> BoxFut<'_, Result<(), WsSendRefused>> {
        self.sink.close(code, reason)
    }
}

impl Connection {
    pub(super) fn new(
        runtime: Arc<ConnectionRuntime>,
        broker: BroadcastBroker,
        registration: Registration,
        caller: Caller,
        lifecycle: Vec<Arc<dyn WsLifecyclePort>>,
        inbound_message_limit: usize,
    ) -> Option<Self> {
        let Some(enrollment) = runtime.enroll() else {
            broker.disconnect(&registration);
            return None;
        };
        let context = Arc::new(WsConnection {
            id: WsConnectionId::new(registration.id().get()),
            caller,
            sender: Arc::new(TransportSender {
                sink: broker.sender(&registration),
                inbound_message_limit,
            }),
        });
        Some(Self {
            runtime,
            broker,
            registration,
            context,
            lifecycle,
            lifetime: None,
            _enrollment: enrollment,
        })
    }

    /// Ends the connection with the credential it was admitted by.
    pub(super) fn with_lifetime(mut self, lifetime: Option<Lifetime>) -> Self {
        self.lifetime = lifetime;
        self
    }

    pub(super) fn context(&self) -> &Arc<WsConnection> {
        &self.context
    }

    pub(super) async fn run(
        self,
        welcome: WsFrame,
        writer_done: impl Future,
        drive: impl for<'a> FnOnce(&'a mut Scheduler) -> BoxFut<'a, ()>,
    ) {
        self.run_with(
            &mut (),
            writer_done,
            move |(), scheduler, greeting| {
                // The drive is polled only once the welcome was written.
                let drive = drive(scheduler);
                Box::pin(async move {
                    if greeting.send(welcome).await {
                        drive.await;
                    }
                })
            },
            |(), _| Box::pin(std::future::ready(())),
        )
        .await;
    }

    /// Runs an enrolled connection whose drive obtains the welcome itself. The connect
    /// hooks run only once [`Welcome::send`] reaches the socket; a drive that returns
    /// without sending it ends the connection with its disconnect hooks alone.
    pub(super) async fn run_with<T>(
        mut self,
        io: &mut T,
        writer_done: impl Future,
        drive: impl for<'a> FnOnce(&'a mut T, &'a mut Scheduler, Welcome<'a>) -> BoxFut<'a, ()>,
        end_io: impl for<'a> FnOnce(&'a mut T, Option<End>) -> BoxFut<'a, ()>,
    ) {
        let mut state = self.runtime.state.subscribe();
        let mut scheduler = self.runtime.scheduler();
        let lifetime = self.lifetime.take();
        let driven = async {
            tokio::select! {
                biased;
                _ = writer_done => {}
                _ = drive(io, &mut scheduler, Welcome { connection: &self }) => {}
            }
        };
        // `None` is the shutdown close, `Some(None)` an end the peer or the drive made.
        let end = tokio::select! {
            biased;
            _ = state.wait_for(|state| matches!(state.phase, Phase::Closing | Phase::Finished)) => None,
            end = Lifetime::guard(lifetime, driven) => Some(end),
        };
        match end {
            None => {
                let close = self.context.sender.close(1001, SHUTDOWN.into());
                scheduler.cancel().await;
                let _ = tokio::join!(close, end_io(io, None));
            }
            // The queued output goes with the retirement, and neither close waits for a
            // handler or for the client to read.
            Some(Some(end)) => {
                let (code, reason) = end.close();
                self.broker.retire_with(&self.registration, code, reason);
                tokio::join!(scheduler.cancel(), end_io(io, Some(end)));
            }
            Some(None) => {
                self.broker.disconnect(&self.registration);
                scheduler.cancel().await;
            }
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
        if self
            .connection
            .broker
            .greet(&self.connection.registration, frame)
            .await
            .is_err()
        {
            return false;
        }
        self.connection.connected().await;
        true
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.broker.disconnect(&self.registration);
    }
}
