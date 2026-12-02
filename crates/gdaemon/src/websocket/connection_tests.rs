//! Controlled socket writes and callback scheduling for the shared connection lifetime.

use std::future::{Future, pending, poll_fn};
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::task::Poll;
use std::time::Duration;

use futures_util::{poll, sink};
use gobby_core::admission::Caller;
use gobby_core::family::websocket::{
    WsClaim, WsClaimPort, WsConnection, WsDisconnectPhase, WsDisconnectReason, WsFrame,
    WsHandlerError, WsLifecyclePort, WsSchedule, WsSendRefused,
};
use gobby_core::route_family::BoxFut;
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};
use tokio::task::AbortHandle;
use tokio::time::{advance, timeout};
use tokio_tungstenite::tungstenite::Message;

use super::broker::{Batch, BroadcastBroker, ConnectionId};
use super::connection::{Connection, ConnectionRuntime};
use super::scheduler::{DURABLE_STOP_TIMEOUT, Scheduler};
use super::subscriptions::EntryMode;

async fn step<T>(future: impl Future<Output = T>, expected: &str) -> T {
    timeout(DURABLE_STOP_TIMEOUT, future).await.expect(expected)
}

fn queued(key: &str) -> WsSchedule {
    WsSchedule::OffLoop {
        chain_key: key.to_owned(),
    }
}

fn durable(key: &str) -> WsSchedule {
    WsSchedule::Durable {
        chain_key: key.to_owned(),
    }
}

type Write = (Message, oneshot::Sender<()>);

struct Socket {
    broker: BroadcastBroker,
    connection: Connection,
    writes: mpsc::UnboundedReceiver<Write>,
    writer_done: oneshot::Receiver<()>,
}

fn socket(runtime: Arc<ConnectionRuntime>, lifecycle: Vec<Arc<dyn WsLifecyclePort>>) -> Socket {
    let broker = BroadcastBroker::default();
    let (write, writes) = mpsc::unbounded_channel::<Write>();
    let (done, writer_done) = oneshot::channel();
    let sink = sink::unfold(write, |write, frame| async move {
        let (permit, sent) = oneshot::channel();
        write.send((frame, permit)).map_err(|_| ())?;
        sent.await.map_err(|_| ())?;
        Ok::<_, ()>(write)
    });
    let registration = broker
        .register(
            ConnectionId::new(1),
            EntryMode::Browser,
            false,
            sink,
            || {
                let _ = done.send(());
            },
        )
        .expect("register test socket");
    let connection = Connection::new(
        runtime,
        broker.clone(),
        registration,
        Caller::ApiKey {
            user_id: "fixture-user".into(),
            machine_id: "fixture-machine".into(),
            key_id: "fixture-key".into(),
        },
        lifecycle,
    )
    .expect("running runtime accepts the socket");
    Socket {
        broker,
        connection,
        writes,
        writer_done,
    }
}

#[tokio::test(start_paused = true)]
async fn read_loop_waits_for_inline_handler() {
    let runtime = ConnectionRuntime::default();
    let mut work = runtime.scheduler();
    let reads = AtomicUsize::new(0);
    let (started, mut running) = oneshot::channel();
    let (release, gate) = oneshot::channel();
    let mut read_loop = pin!(async {
        let mut gate = Some((started, gate));
        while poll_fn(|_| {
            let count = reads.load(Ordering::Relaxed);
            if count < 2 {
                reads.store(count + 1, Ordering::Relaxed);
            }
            Poll::Ready(count < 2)
        })
        .await
        {
            let gated = gate.take();
            work.dispatch(WsSchedule::OnLoop, async move {
                if let Some((started, gate)) = gated {
                    started.send(()).expect("record inline start");
                    gate.await.expect("release inline handler");
                }
            })
            .await;
        }
    });
    assert!(
        poll!(&mut read_loop).is_pending(),
        "the read loop must wait for the inline handler"
    );
    assert_eq!(running.try_recv(), Ok(()));
    assert_eq!(reads.load(Ordering::Relaxed), 1);
    release.send(()).expect("release callback");
    step(read_loop, "the read loop resumes").await;
    assert_eq!(reads.load(Ordering::Relaxed), 2);
}

struct ClaimPort {
    claim: &'static [WsClaim],
    events: mpsc::UnboundedSender<&'static str>,
    gate: Option<tokio::sync::Mutex<oneshot::Receiver<()>>>,
}

impl WsClaimPort for ClaimPort {
    fn claims(&self) -> &'static [WsClaim] {
        self.claim
    }

    fn handle<'a>(
        &'a self,
        _connection: &'a WsConnection,
        message_type: &'static str,
        _frame: Value,
    ) -> BoxFut<'a, Result<(), WsHandlerError>> {
        Box::pin(async move {
            self.events
                .send(message_type)
                .expect("record callback start");
            if let Some(gate) = &self.gate {
                (&mut *gate.lock().await)
                    .await
                    .expect("release first callback");
            }
            Ok(())
        })
    }
}

async fn dispatch_claim(
    scheduler: &mut Scheduler,
    context: &Arc<WsConnection>,
    port: ClaimPort,
) -> Option<AbortHandle> {
    let claim = &port.claims()[0];
    let frame = json!({"type":claim.message_type});
    let context = Arc::clone(context);
    scheduler
        .dispatch((claim.schedule)(&frame), async move {
            port.handle(&context, claim.message_type, frame)
                .await
                .expect("fixture claim succeeds");
        })
        .await
}

#[tokio::test(start_paused = true)]
async fn off_loop_orders_same_key_and_runs_distinct_keys() {
    let runtime = Arc::new(ConnectionRuntime::default());
    let fixture = socket(runtime.clone(), vec![]);
    let context = fixture.connection.context();
    let mut scheduler = runtime.scheduler();
    let (events, mut replies) = mpsc::unbounded_channel();
    let (release, gate) = oneshot::channel();
    let first = ClaimPort {
        claim: &[WsClaim {
            message_type: "first_owner",
            schedule: |_| queued("a"),
        }],
        events: events.clone(),
        gate: Some(tokio::sync::Mutex::new(gate)),
    };
    let second = ClaimPort {
        claim: &[WsClaim {
            message_type: "second_owner",
            schedule: |_| queued("a"),
        }],
        events: events.clone(),
        gate: None,
    };
    let other = ClaimPort {
        claim: &[WsClaim {
            message_type: "other_key",
            schedule: |_| queued("b"),
        }],
        events,
        gate: None,
    };
    dispatch_claim(&mut scheduler, context, first).await;
    assert_eq!(
        step(replies.recv(), "the first off-loop callback starts").await,
        Some("first_owner")
    );
    dispatch_claim(&mut scheduler, context, second).await;
    dispatch_claim(&mut scheduler, context, other).await;
    assert_eq!(
        step(replies.recv(), "the other key can finish").await,
        Some("other_key")
    );
    assert!(replies.try_recv().is_err());
    release.send(()).expect("release first key");
    assert_eq!(
        step(replies.recv(), "the second owner follows the first").await,
        Some("second_owner")
    );
    scheduler.cancel().await;
}

#[tokio::test(start_paused = true)]
async fn durable_predecessor_fences_waiter_and_survives_close() {
    let runtime = Arc::new(ConnectionRuntime::default());
    let Socket {
        connection,
        writes,
        writer_done,
        ..
    } = socket(runtime.clone(), vec![]);
    let sender = Arc::clone(&connection.context().sender);
    let (peer_end, peer_closed) = oneshot::channel();
    let (first_started, started) = oneshot::channel();
    let (complete_first, release) = oneshot::channel();
    let (queued_last, admitted) = oneshot::channel();
    let (events, mut replies) = mpsc::unbounded_channel();
    let (late_reply, result) = oneshot::channel();
    let first_events = events.clone();

    let run =
        tokio::spawn(
            connection.run(WsFrame::Text("welcome".into()), writer_done, |scheduler| {
                Box::pin(async move {
                    scheduler
                        .dispatch(durable("a"), async move {
                            first_started.send(()).expect("record durable start");
                            release.await.expect("release durable predecessor");
                            first_events.send("first mutation").expect("first mutation");
                            let receipt = sender.send(WsFrame::Text("late".into())).await;
                            late_reply.send(receipt).expect("record late reply");
                        })
                        .await;
                    started.await.expect("durable starts before its dependents");
                    let skipped_events = events.clone();
                    let skipped = scheduler
                        .dispatch(queued("a"), async move {
                            skipped_events
                                .send("cancelled task ran")
                                .expect("record unexpected work");
                        })
                        .await
                        .expect("cancellable waiter is scheduled");
                    skipped.abort();
                    scheduler
                        .dispatch(durable("a"), async move {
                            events.send("last mutation").expect("last mutation");
                        })
                        .await;
                    queued_last
                        .send(())
                        .expect("record last mutation enrollment");
                    let _ = peer_closed.await;
                })
            }),
        );
    let mut writes = writes;
    let (_, permit) = step(writes.recv(), "welcome queued")
        .await
        .expect("welcome write");
    permit.send(()).expect("write welcome");
    step(admitted, "both durable callbacks enrolled")
        .await
        .expect("admission");
    peer_end.send(()).expect("close peer");
    step(run, "socket cleanup joins cancellable work")
        .await
        .expect("socket runner");
    assert!(
        replies.try_recv().is_err(),
        "last durable work cannot bypass its predecessor"
    );
    complete_first
        .send(())
        .expect("durable predecessor survives socket close");
    assert_eq!(
        step(result, "late reply settles").await,
        Ok(Err(WsSendRefused))
    );
    assert_eq!(
        step(replies.recv(), "first durable mutation").await,
        Some("first mutation")
    );
    assert_eq!(
        step(replies.recv(), "last durable mutation").await,
        Some("last mutation")
    );
    assert!(writes.try_recv().is_err());
}

#[derive(Debug, Eq, PartialEq)]
enum Event {
    Connected(&'static str),
    Disconnected(&'static str, WsDisconnectReason),
    MetadataRead(bool),
}

struct Hook {
    name: &'static str,
    phase: WsDisconnectPhase,
    events: mpsc::UnboundedSender<Event>,
    metadata: Arc<AtomicBool>,
}

impl WsLifecyclePort for Hook {
    fn connected<'a>(&'a self, _: &'a WsConnection) -> BoxFut<'a, Result<(), WsHandlerError>> {
        Box::pin(async {
            self.events
                .send(Event::Connected(self.name))
                .expect("record connect");
            Ok(())
        })
    }

    fn disconnect_phase(&self) -> WsDisconnectPhase {
        self.phase
    }

    fn disconnected<'a>(
        &'a self,
        _: &'a WsConnection,
        reason: WsDisconnectReason,
    ) -> BoxFut<'a, Result<(), WsHandlerError>> {
        Box::pin(async move {
            self.events
                .send(Event::Disconnected(self.name, reason))
                .expect("record disconnect");
            match self.name {
                "consumer" => {
                    self.events
                        .send(Event::MetadataRead(self.metadata.load(Ordering::Relaxed)))
                        .expect("record metadata lookup");
                }
                "owner" => self.metadata.store(false, Ordering::Relaxed),
                "attachment" => return Err(WsHandlerError),
                _ => {}
            }
            Ok(())
        })
    }
}

fn hook(
    name: &'static str,
    phase: WsDisconnectPhase,
    events: &mpsc::UnboundedSender<Event>,
    metadata: &Arc<AtomicBool>,
) -> Arc<dyn WsLifecyclePort> {
    Arc::new(Hook {
        name,
        phase,
        events: events.clone(),
        metadata: metadata.clone(),
    })
}

#[tokio::test(start_paused = true)]
async fn welcome_write_controls_connect_and_disconnect() {
    let runtime = Arc::new(ConnectionRuntime::default());
    let (events, mut observed) = mpsc::unbounded_channel();
    let metadata = Arc::new(AtomicBool::new(true));
    let ports = vec![
        hook("consumer", WsDisconnectPhase::Session, &events, &metadata),
        hook("owner", WsDisconnectPhase::Session, &events, &metadata),
        hook(
            "attachment",
            WsDisconnectPhase::Attachment,
            &events,
            &metadata,
        ),
    ];
    let Socket {
        connection,
        mut writes,
        writer_done,
        ..
    } = socket(runtime.clone(), ports);
    let (peer_end, peer_closed) = oneshot::channel();
    let sender = Arc::clone(&connection.context().sender);
    let run = tokio::spawn(
        connection.run(WsFrame::Text("welcome".into()), writer_done, |_| {
            Box::pin(async move {
                let _ = peer_closed.await;
            })
        }),
    );
    let (first, permit) = step(writes.recv(), "welcome is queued")
        .await
        .expect("welcome write");
    assert_eq!(first, Message::text("welcome"));
    assert!(
        observed.try_recv().is_err(),
        "enqueue does not trigger connect hooks"
    );
    permit.send(()).expect("write welcome");
    for name in ["consumer", "owner", "attachment"] {
        assert_eq!(
            step(observed.recv(), "connect runs after welcome").await,
            Some(Event::Connected(name))
        );
    }

    drop(sender.send(WsFrame::Text("writer failure".into())));
    let (_, failed_write) = step(writes.recv(), "write failure pending")
        .await
        .expect("failed write");
    drop(failed_write);
    let _ = peer_end.send(());
    step(run, "the close race finishes")
        .await
        .expect("socket runner");
    for event in [
        Event::Disconnected("attachment", WsDisconnectReason::SocketClose),
        Event::Disconnected("consumer", WsDisconnectReason::SocketClose),
        Event::MetadataRead(true),
        Event::Disconnected("owner", WsDisconnectReason::SocketClose),
    ] {
        assert_eq!(observed.try_recv(), Ok(event));
    }
    assert!(observed.try_recv().is_err());

    let ports = vec![hook(
        "welcome failure",
        WsDisconnectPhase::Session,
        &events,
        &metadata,
    )];
    let Socket {
        connection,
        mut writes,
        writer_done,
        ..
    } = socket(runtime, ports);
    let run = tokio::spawn(
        connection.run(WsFrame::Text("welcome".into()), writer_done, |_| {
            Box::pin(pending())
        }),
    );
    let (_, failure) = step(writes.recv(), "welcome enters the writer")
        .await
        .expect("welcome write");
    drop(failure);
    step(run, "failed welcome is finalized")
        .await
        .expect("socket runner");
    assert_eq!(
        observed.try_recv(),
        Ok(Event::Disconnected(
            "welcome failure",
            WsDisconnectReason::SocketClose
        ))
    );
    assert!(observed.try_recv().is_err());
}

struct Finished(Option<oneshot::Sender<()>>);

impl Drop for Finished {
    fn drop(&mut self) {
        if let Some(finished) = self.0.take() {
            let _ = finished.send(());
        }
    }
}

#[tokio::test(start_paused = true)]
async fn shutdown_drains_durable_work_under_python_stop_bound() {
    let runtime = Arc::new(ConnectionRuntime::default());
    let (events, mut observed) = mpsc::unbounded_channel();
    let metadata = Arc::new(AtomicBool::new(true));
    let ports = vec![hook(
        "shutdown",
        WsDisconnectPhase::Session,
        &events,
        &metadata,
    )];
    let Socket {
        connection,
        mut writes,
        writer_done,
        ..
    } = socket(runtime.clone(), ports);
    let (ready, started) = oneshot::channel();
    let (dropped, mut finished) = oneshot::channel();
    let (release, hold) = oneshot::channel();
    let (drained, mut completed) = oneshot::channel();
    let run =
        tokio::spawn(
            connection.run(WsFrame::Text("welcome".into()), writer_done, |scheduler| {
                Box::pin(async move {
                    scheduler
                        .dispatch(durable("finish"), async move {
                            hold.await.expect("release drainable work");
                            drained.send(()).expect("record graceful completion");
                        })
                        .await;
                    scheduler
                        .dispatch(durable("never"), async move {
                            let _finished = Finished(Some(dropped));
                            ready.send(()).expect("record outstanding durable callback");
                            pending::<()>().await;
                        })
                        .await;
                    pending().await
                })
            }),
        );
    let (_, permit) = step(writes.recv(), "welcome queues")
        .await
        .expect("welcome write");
    permit.send(()).expect("write welcome");
    assert_eq!(
        step(observed.recv(), "connection initialized").await,
        Some(Event::Connected("shutdown"))
    );
    step(started, "durable callback starts")
        .await
        .expect("durable callback running");

    let deactivated = AtomicBool::new(false);
    let mut shutdown = pin!(runtime.shutdown(async { deactivated.store(true, Ordering::Relaxed) }));
    assert!(poll!(&mut shutdown).is_pending());
    let (last, permit) = step(writes.recv(), "shutdown queues a close")
        .await
        .expect("close write");
    assert!(deactivated.load(Ordering::Relaxed));
    let Message::Close(Some(last)) = last else {
        panic!("expected a close frame");
    };
    assert_eq!(u16::from(last.code), 1001);
    permit.send(()).expect("write shutdown close");
    assert_eq!(
        step(observed.recv(), "shutdown disconnect before durable drain").await,
        Some(Event::Disconnected(
            "shutdown",
            WsDisconnectReason::DaemonShutdown
        )),
    );
    assert!(poll!(&mut shutdown).is_pending());
    release.send(()).expect("started work survives until drain");
    step(&mut completed, "graceful durable work completes")
        .await
        .expect("durable completion");
    let tick = Duration::from_millis(1);
    advance(DURABLE_STOP_TIMEOUT - tick).await;
    assert!(poll!(&mut shutdown).is_pending());
    assert!(finished.try_recv().is_err());
    advance(tick).await;
    step(shutdown, "remaining durable work is cancelled and joined").await;
    assert_eq!(finished.try_recv(), Ok(()));
    step(run, "socket task exits").await.expect("socket runner");
}

#[tokio::test(start_paused = true)]
async fn shutdown_reason_follows_active_shutdown_during_peer_close() {
    let runtime = Arc::new(ConnectionRuntime::default());
    let (events, mut observed) = mpsc::unbounded_channel();
    let metadata = Arc::new(AtomicBool::new(true));
    let ports = vec![hook(
        "racing peer",
        WsDisconnectPhase::Session,
        &events,
        &metadata,
    )];
    let Socket {
        broker,
        connection,
        mut writes,
        writer_done,
    } = socket(runtime.clone(), ports);
    let (peer_end, peer_closed) = oneshot::channel();
    let run = tokio::spawn(
        connection.run(WsFrame::Text("welcome".into()), writer_done, |_| {
            Box::pin(async move {
                let _ = peer_closed.await;
            })
        }),
    );
    let (_, permit) = step(writes.recv(), "welcome queues")
        .await
        .expect("welcome write");
    permit.send(()).expect("write welcome");
    assert_eq!(
        step(observed.recv(), "connection initialized").await,
        Some(Event::Connected("racing peer"))
    );

    let (deactivated, release) = oneshot::channel();
    let mut shutdown =
        pin!(runtime.shutdown(async { release.await.expect("finish deactivation") }));
    assert!(poll!(&mut shutdown).is_pending());
    peer_end.send(()).expect("peer closes first");
    assert!(
        step(writes.recv(), "peer close retires the socket")
            .await
            .is_none()
    );
    assert_eq!(broker.connection_count(), 0);
    assert!(
        observed.try_recv().is_err(),
        "disconnect hooks wait for deactivation"
    );
    deactivated.send(()).expect("allow shutdown hooks");
    step(shutdown, "shutdown joins the racing peer").await;
    step(run, "peer cleanup completed")
        .await
        .expect("socket runner");
    assert_eq!(
        observed.try_recv(),
        Ok(Event::Disconnected(
            "racing peer",
            WsDisconnectReason::DaemonShutdown
        ))
    );
}
